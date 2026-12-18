import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// Resident tests of the production DirectoryScrollController wired to the
/// real WorkerWindowRig through the workers-panel scroll scope — the SAME
/// input machine as the session directory, fed by the worker pass's own
/// geometry facts. Geometry is explicitly synthetic exactly like the
/// session-directory resident tests: rows are stamped at variable heights,
/// the viewport is positioned so the production measurement yields the
/// intended distance, and the stamp is the model's actual worker-window
/// layout stamp. The boundary id is always the model's cached first-gap
/// boundary, never a scan.
@Suite struct WorkerPanelScrollTests {

    // MARK: - Reusable helpers

    @MainActor
    static func syntheticGeometry(rig: WorkerWindowRig,
                                  boundaryIndex: Int,
                                  distance: Double,
                                  viewportLength: Double = 800) throws -> DirectoryScrollGeometry {
        let boundaryId = try #require(rig.model.workerWindowBoundaries[SID]?.rowId,
                                      "model has no cached first-gap boundary")
        #expect(boundaryId == rig.ids[boundaryIndex],
                "cached boundary \(boundaryId) != expected row \(boundaryIndex)")
        func height(_ index: Int) -> Double { Double(44 + (index % 6) * 9) }
        var frames: [CGRect] = []
        var y = 0.0
        for index in 0...boundaryIndex {
            frames.append(CGRect(x: 0, y: y, width: 390, height: height(index)))
            y += height(index)
        }
        let boundaryFrame = frames[boundaryIndex]
        let precedingFrame = boundaryIndex > 0 ? frames[boundaryIndex - 1] : nil
        let viewport = CGRect(x: 0,
                              y: boundaryFrame.minY - distance - viewportLength,
                              width: 390,
                              height: viewportLength)
        let measured = DirectoryScrollMeasurement.measure(viewport: viewport,
                                                          boundary: boundaryFrame,
                                                          preceding: precedingFrame)
        let serial = rig.model.workerWindowLayoutStamps[SID] ?? 0
        return DirectoryScrollGeometry(boundaryId: boundaryId,
                                       distance: measured.distance,
                                       isPast: measured.isPast,
                                       viewportLength: viewportLength,
                                       layoutSerial: serial)
    }

    @MainActor
    static func install(_ controller: DirectoryScrollController,
                        rig: WorkerWindowRig,
                        geometry: DirectoryScrollGeometry?,
                        owner: String,
                        allowed: Bool = true) {
        controller.updateGeometry(geometry,
                                  serial: rig.model.workerWindowLayoutStamps[SID] ?? 0,
                                  interactionAllowed: allowed,
                                  surfaceOwner: owner)
    }

    @MainActor
    func makeController(rig: WorkerWindowRig,
                        owner: String) async throws -> DirectoryScrollController {
        rig.model.claimWorkerPanelSurface(sessionId: SID, owner: owner)
        await rig.enter(owner: owner)
        return DirectoryScrollController(
            scope: workerPanelScrollScope(model: rig.model, sessionId: SID))
    }

    // MARK: - Real pan/inertia budget over a 121-row worker pass

    @MainActor
    @Test func panAndInertiaConsumeExactlyTwoBatchesWithExactIds() async throws {
        let rig = try WorkerWindowRig(count: 121)
        try await rig.connect()
        let owner = "worker-scroll-one"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }

        let ids = rig.ids
        #expect(ids.count == 121)
        #expect(rig.rowCalls.isEmpty, "initial window must not page")

        // Idle layout, far geometry and upward movement are pure noise:
        // zero demand, zero calls, nil tasks.
        let farGeometry = try Self.syntheticGeometry(rig: rig,
                                                     boundaryIndex: 30,
                                                     distance: 5000)
        Self.install(controller, rig: rig, geometry: farGeometry, owner: owner)
        controller.inputBegan()
        #expect(controller.inputChanged(translation: 12) == nil,
                "upward pan must not request")
        #expect(controller.inputChanged(translation: -12) == nil,
                "far boundary must not request")
        #expect(rig.rowCalls.isEmpty, "pure layout/upward/far caused a fetch")

        // Actual pan to the near threshold reaches exactly rows 30..<60.
        let nearOne = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 30,
                                                 distance: 120)
        Self.install(controller, rig: rig, geometry: nearOne, owner: owner)
        let first = try #require(controller.inputChanged(translation: -24),
                                 "near toward-end pan produced no scoped request")
        #expect(await first.value == true, "first automatic page did not load")
        #expect(rig.rowCalls.count == 1)
        #expect(rig.rowCalls.last?.ids == Array(ids[30..<60]),
                "first page ids must be exactly rows 30..<60")
        try rig.expectLoadedRows(upTo: 60)
        // Same-geometry continued pan cannot re-consume.
        #expect(controller.inputChanged(translation: -36) == nil,
                "same boundary after consumption must not re-request")
        #expect(rig.rowCalls.count == 1)

        // Native deceleration fact after inputEnded reaches rows 60..<90.
        let nearTwo = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 60,
                                                 distance: 100)
        func inertiaGeometry(_ shift: Double) -> DirectoryScrollGeometry {
            let rows = [58, 59].map {
                DirectoryScrollReferenceRow(id: ids[$0],
                                            ordinal: $0,
                                            minY: 700 + Double($0 - 58) * 44 - shift,
                                            height: 44)
            }
            return DirectoryScrollGeometry(boundaryId: nearTwo.boundaryId,
                                           distance: nearTwo.distance,
                                           isPast: nearTwo.isPast,
                                           viewportLength: nearTwo.viewportLength,
                                           layoutSerial: nearTwo.layoutSerial,
                                           referenceRows: rows)
        }
        Self.install(controller, rig: rig, geometry: inertiaGeometry(0), owner: owner)
        controller.inputEnded()
        controller.inertiaBegan(offsetY: 400)
        Self.install(controller, rig: rig, geometry: inertiaGeometry(2), owner: owner)
        let second = try #require(controller.inertiaFrame(offsetY: 402),
                                  "toward-end inertia frame produced no scoped request")
        #expect(await second.value == true, "second automatic page did not load")
        #expect(rig.rowCalls.count == 2)
        #expect(rig.rowCalls.last?.ids == Array(ids[60..<90]),
                "second page ids must be exactly rows 60..<90")
        try rig.expectLoadedRows(upTo: 90)

        // A third page in one gesture is refused — the two-batch cap.
        let nearThree = try Self.syntheticGeometry(rig: rig,
                                                   boundaryIndex: 90,
                                                   distance: 80)
        Self.install(controller, rig: rig, geometry: nearThree, owner: owner)
        #expect(controller.inertiaFrame(offsetY: 404) == nil,
                "third page in one gesture must be refused")
        #expect(rig.rowCalls.count == 2, "refused third page still fetched")
        controller.inertiaEnded()

        print("worker pan-inertia pages=\(rig.rowCalls.count) first=\(ids[30]) second=\(ids[60]) refusedBoundary=\(ids[90]) loaded=90/121")
    }

    // MARK: - Stopped gesture and layout noise never fetch

    @MainActor
    @Test func stoppedGestureAndLayoutNoiseFetchNothing() async throws {
        let rig = try WorkerWindowRig(count: 121)
        try await rig.connect()
        let owner = "worker-scroll-stopped"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }
        let ids = rig.ids

        let firstGeometry = try Self.syntheticGeometry(rig: rig,
                                                       boundaryIndex: 30,
                                                       distance: 120)
        Self.install(controller, rig: rig, geometry: firstGeometry, owner: owner)
        controller.inputBegan()
        let first = try #require(controller.inputChanged(translation: -24))
        #expect(await first.value == true)
        #expect(rig.rowCalls.count == 1)
        try rig.expectLoadedRows(upTo: 60)

        // End the touch, close inertia: the gesture is over. Layout-only
        // churn around the same boundary must not reopen it or mint demand.
        let secondGeometry = try Self.syntheticGeometry(rig: rig,
                                                        boundaryIndex: 60,
                                                        distance: 100)
        Self.install(controller, rig: rig, geometry: secondGeometry, owner: owner)
        controller.inputEnded()
        controller.inertiaUnavailable()

        for (distance, viewportLength) in [(100.0, 800.0), (91.0, 760.0), (109.0, 840.0)] {
            let churned = try Self.syntheticGeometry(rig: rig,
                                                     boundaryIndex: 60,
                                                     distance: distance,
                                                     viewportLength: viewportLength)
            Self.install(controller, rig: rig, geometry: churned, owner: owner)
            #expect(controller.inertiaFrame(offsetY: 402 + distance) == nil,
                    "layout churn after inertiaUnavailable rearmed inertia")
            #expect(controller.inputChanged(translation: -30 - distance) == nil,
                    "reentry after inputEnded rearmed touch input")
        }
        #expect(rig.rowCalls.count == 1,
                "layout noise or reentry spent the stopped gesture's second page")

        // A genuinely fresh touch may spend exactly that second page.
        Self.install(controller, rig: rig, geometry: secondGeometry, owner: owner)
        controller.inputBegan()
        let second = try #require(controller.inputChanged(translation: -22),
                                  "fresh toward-end gesture produced no scoped request")
        #expect(await second.value == true)
        #expect(rig.rowCalls.count == 2)
        #expect(rig.rowCalls.last?.ids == Array(ids[60..<90]))
        #expect(controller.inputChanged(translation: -34) == nil,
                "same fresh gesture must not spend another page immediately")
        #expect(rig.rowCalls.count == 2)
        controller.inputEnded()
        print("worker stopped-gesture pages=\(rig.rowCalls.count) afterChurn=no extra fetch")
    }

    // MARK: - Occlusion blocks automatic paging; failure stickiness holds

    @MainActor
    @Test func occlusionBlocksAutomaticAndFailedPageNeverScrollRetries() async throws {
        let rig = try WorkerWindowRig(count: 61)
        try await rig.connect()
        let owner = "worker-scroll-occlusion"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }
        let ids = rig.ids

        let nearOne = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 30,
                                                 distance: 100)
        Self.install(controller, rig: rig, geometry: nearOne, owner: owner)
        controller.inputBegan()
        let first = try #require(controller.inputChanged(translation: -20))
        #expect(await first.value == true)
        #expect(rig.rowCalls.count == 1)
        try rig.expectLoadedRows(upTo: 60)

        // Occlusion: interaction disallowed — continued input mints nothing.
        let nearTwo = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 60,
                                                 distance: 90)
        Self.install(controller, rig: rig, geometry: nearTwo, owner: owner, allowed: false)
        #expect(controller.inputChanged(translation: -32) == nil,
                "occluded surface must not accept demand")
        #expect(rig.rowCalls.count == 1, "occlusion caused a fetch")
        #expect(rig.model.workerRow(sessionId: SID, taskId: ids[60]) == nil)

        // Manual paging is deliberately unrestricted: the final row loads.
        await rig.model.loadMoreWorkerRows(sessionId: SID)
        #expect(rig.rowCalls.count == 2)
        #expect(rig.rowCalls.last?.ids == [ids[60]],
                "manual remainder must be exactly the single final row")
        try rig.expectLoadedRows(upTo: 61)
        #expect(rig.model.workerWindowComplete[SID] == true)

        // Failure stickiness in a fresh small pass: scrolling never retries.
        let failRig = try WorkerWindowRig(count: 45)
        try await failRig.connect()
        let failOwner = "worker-scroll-fail"
        let failController = try await makeController(rig: failRig, owner: failOwner)
        defer { failController.detach() }
        let failIds = failRig.ids
        let producerAttempts = UnsafeBox(0)
        failRig.harness.factory.errorRoute = { method, _ in
            guard method == "worker/rows" else { return nil }
            producerAttempts.set(producerAttempts.value + 1)
            return rpcError(message: "worker page original", dataCode: "PAGE_ERR")
        }
        let failNear = try Self.syntheticGeometry(rig: failRig,
                                                  boundaryIndex: 30,
                                                  distance: 100)
        Self.install(failController, rig: failRig, geometry: failNear, owner: failOwner)
        failController.inputBegan()
        if let failed = failController.inputChanged(translation: -20) {
            _ = await failed.value
        }
        #expect(producerAttempts.value == 1, "failing page must be attempted exactly once")
        #expect(failRig.rowCalls.isEmpty,
                "the errored request throws before route instrumentation")
        #expect(failRig.model.panelErrors[SID]?["workers"]?.contains("worker page original") == true,
                "failed page must retain the original error")
        #expect(failRig.model.workerRow(sessionId: SID, taskId: failIds[30]) == nil)

        // A genuinely new pan after the failed page never retries it.
        failController.inputEnded()
        let failRetry = try Self.syntheticGeometry(rig: failRig,
                                                   boundaryIndex: 30,
                                                   distance: 90)
        Self.install(failController, rig: failRig, geometry: failRetry, owner: failOwner)
        failController.inputBegan()
        #expect(failController.inputChanged(translation: -16) == nil,
                "failed page must not be retried by a new pan")
        #expect(producerAttempts.value == 1, "scroll retried a failed page")
        #expect(failRig.rowCalls.isEmpty, "new pan issued another request attempt")
        print("worker failure-stickiness producerAttempts=\(producerAttempts.value) rowCalls=\(failRig.rowCalls.count)")
    }

    // MARK: - Parked automatic request is fenced across surface re-entry

    @MainActor
    @Test func parkedAutomaticRequestIsFencedAcrossSurfaceReenter() async throws {
        let rig = try WorkerWindowRig(count: 61)
        try await rig.connect()
        let owner = "worker-scroll-gate"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }
        let ids = rig.ids

        let connection = rig.harness.factory.connection(0)
        connection.gate("worker/rows")
        var gated = true
        defer {
            if gated { connection.ungate("worker/rows") }
        }

        // Park the actual automatic request inside the gated worker/rows.
        let attemptsBeforeParked = rig.rowCalls.count
        let cursor = rig.harness.log.cursor()
        let near = try Self.syntheticGeometry(rig: rig,
                                              boundaryIndex: 30,
                                              distance: 100)
        Self.install(controller, rig: rig, geometry: near, owner: owner)
        controller.inputBegan()
        let parked = try #require(controller.inputChanged(translation: -20),
                                  "no scoped automatic request was dispatched")
        try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "worker/rows" && $0.stage == "parked"
        } != nil, "automatic page never reached the gate")

        // Leave the surface and re-enter with the same ids under a new
        // owner — the re-entry generation voids the old read's install.
        rig.model.endWorkerPanelSurface(sessionId: SID, owner: owner)
        let newOwner = "worker-scroll-gate-new"
        rig.model.claimWorkerPanelSurface(sessionId: SID, owner: newOwner)
        await rig.enter(owner: newOwner)

        connection.ungate("worker/rows")
        gated = false
        _ = await parked.value

        // The stale gated request may reach the responder; its install
        // must be fenced — row 30 of the OLD appearance stays empty in the
        // NEW pass (the re-entry window re-supplied the first 30 rows, so
        // the proof is the absence of row 60's generation, but row 30
        // itself IS re-supplied by the window: the fencing proof is that
        // the old batch's rows 30..<60 never extend beyond the window's
        // own coverage).
        #expect(rig.rowCalls.count == attemptsBeforeParked + 1,
                "stale gated request was not the single attempted page")
        #expect(rig.rowCalls.last?.ids == Array(ids[30..<60]))
        #expect(rig.model.workerRow(sessionId: SID, taskId: ids[59]) == nil,
                "the stale page must not extend the new pass's loaded prefix")
        #expect(rig.model.workerRow(sessionId: SID, taskId: ids[35]) == nil,
                "a row beyond the entry window's coverage must not be installed by the stale page")

        // The new owner can genuinely read: a fresh real pan pages rows 30..<60.
        let newController = DirectoryScrollController(
            scope: workerPanelScrollScope(model: rig.model, sessionId: SID))
        defer { newController.detach() }
        let newNear = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 30,
                                                 distance: 100)
        Self.install(newController, rig: rig, geometry: newNear, owner: newOwner)
        newController.inputBegan()
        let fresh = try #require(newController.inputChanged(translation: -20),
                                 "new owner pan produced no scoped request")
        #expect(await fresh.value == true, "new owner page did not load")
        #expect(rig.rowCalls.count == attemptsBeforeParked + 2)
        #expect(rig.rowCalls.last?.ids == Array(ids[30..<60]))
        try rig.expectLoadedRows(upTo: 60)
        print("worker gate-fence attempted=\(rig.rowCalls.count) installed=60")
    }

    // MARK: - VoiceOver focus and accepted page coalesce in either order

    @MainActor
    @Test func voiceOverFocusAndAcceptedPageCoalesceInEitherOrder() async throws {
        for focusFirst in [false, true] {
            let rig = try WorkerWindowRig(count: 121)
            try await rig.connect()
            let owner = focusFirst ? "worker-vo-focus-first" : "worker-vo-scroll-first"
            let controller = try await makeController(rig: rig, owner: owner)
            defer { controller.detach() }
            let ids = rig.ids
            let connection = rig.harness.factory.connection(0)
            connection.gate("worker/rows")
            defer { connection.ungate("worker/rows") }

            let near = try Self.syntheticGeometry(rig: rig,
                                                  boundaryIndex: 30,
                                                  distance: 60)
            let visible = DirectoryScrollReferenceRow(id: ids[30],
                                                      ordinal: 30,
                                                      minY: near.viewportLength - 100,
                                                      height: 44)
            let visibleDistance = near.viewportLength - (visible.minY + visible.height)
            let geometry = DirectoryScrollGeometry(
                boundaryId: near.boundaryId,
                distance: visibleDistance,
                isPast: near.isPast,
                viewportLength: near.viewportLength,
                layoutSerial: near.layoutSerial,
                referenceRows: [visible],
                visibleMissingId: ids[30],
                visibleMissingOrdinal: 30)
            Self.install(controller, rig: rig, geometry: geometry, owner: owner)
            var forwarded = 0
            controller.nativeScrollPerformer = { edge in
                forwarded += 1
                return edge == .bottom
            }
            var focusTask: Task<Bool, Never>?
            let marker = rig.harness.log.cursor()
            if focusFirst {
                controller.focusChanged(sessionId: ids[30])
                focusTask = controller.requestFocusedAutomaticPage(sessionId: ids[30])
            } else {
                #expect(controller.voiceOverScrollAction(.bottom))
            }

            try #require(await rig.harness.log.nextBounded(after: marker, timeout: 1) {
                $0.method == "worker/rows" && $0.stage == "parked"
            } != nil)
            if focusFirst {
                #expect(controller.voiceOverScrollAction(.bottom))
            } else {
                controller.focusChanged(sessionId: ids[30])
                focusTask = controller.requestFocusedAutomaticPage(sessionId: ids[30])
            }
            connection.ungate("worker/rows")
            _ = await focusTask?.value
            let installed = await awaitPublished("coalesced worker VO batch",
                                                 rig.model.workerWindowRowsPublisher,
                                                 deadlineNs: 1_000_000_000) { _ in
                rig.model.workerRow(sessionId: SID, taskId: ids[30]) != nil
                    && rig.model.workerRow(sessionId: SID, taskId: ids[31]) != nil
            }
            #expect(installed)
            #expect(forwarded == 1)
            #expect(rig.rowCalls.map(\.ids) == [Array(ids[30..<60])],
                    "focus and the accepted page must coalesce into exactly one batch")
            print("worker VO coalesce focusFirst=\(focusFirst) forwards=\(forwarded) calls=\(rig.rowCalls.count)")
        }
    }

    // MARK: - Independent focused placeholders complete exact batches

    @MainActor
    @Test func independentVisibleFocusCompletesExactBatches() async throws {
        let rig = try WorkerWindowRig(count: 121)
        try await rig.connect()
        let owner = "worker-vo-independent"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }
        let ids = rig.ids

        for boundary in [30, 60, 90] {
            let base = try Self.syntheticGeometry(rig: rig,
                                                  boundaryIndex: boundary,
                                                  distance: 60)
            let visible = DirectoryScrollReferenceRow(id: ids[boundary],
                                                      ordinal: boundary,
                                                      minY: 700,
                                                      height: 44)
            let visibleDistance = base.viewportLength - (visible.minY + visible.height)
            let geometry = DirectoryScrollGeometry(
                boundaryId: base.boundaryId,
                distance: visibleDistance,
                isPast: base.isPast,
                viewportLength: base.viewportLength,
                layoutSerial: base.layoutSerial,
                referenceRows: [visible],
                visibleMissingId: ids[boundary],
                visibleMissingOrdinal: boundary)
            Self.install(controller, rig: rig, geometry: geometry, owner: owner)
            controller.focusChanged(sessionId: ids[boundary])
            let page = try #require(controller.requestFocusedAutomaticPage(sessionId: ids[boundary]),
                                    "visible independent focus at row \(boundary) produced no request")
            #expect(await page.value == true,
                    "focused batch at row \(boundary) did not complete")
        }

        let expected = [Array(ids[30..<60]), Array(ids[60..<90]), Array(ids[90..<120])]
        #expect(rig.rowCalls.map(\.ids) == expected,
                "independent focus batches must have exactly these task ids")
        try rig.expectLoadedRows(upTo: 120)
        #expect(rig.model.workerRow(sessionId: SID, taskId: ids[120]) == nil,
                "the final row stays unloaded — focus batches never overflow")
        print("worker independent-focus batches=\(rig.rowCalls.map(\.ids.count))")
    }

    // MARK: - Tiny inertia follows the visible far reader

    @MainActor
    @Test func tinyInertiaTargetsVisibleMissingReaderWithoutBackfilling() async throws {
        let rig = try WorkerWindowRig(count: 121)
        try await rig.connect()
        let owner = "worker-scroll-visible-missing"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }
        let ids = rig.ids

        let firstGeometry = try Self.syntheticGeometry(rig: rig,
                                                       boundaryIndex: 30,
                                                       distance: 120)
        Self.install(controller, rig: rig, geometry: firstGeometry, owner: owner)
        controller.inputBegan()
        let first = try #require(controller.inputChanged(translation: -24))
        #expect(await first.value == true)
        #expect(rig.rowCalls.map(\.ids) == [Array(ids[30..<60])])
        try rig.expectLoadedRows(upTo: 60)

        // The first boundary is still row 60, but the mounted reader
        // position is far ahead at missing row 96.
        let advanced = try Self.syntheticGeometry(rig: rig,
                                                  boundaryIndex: 60,
                                                  distance: 120)
        let readerRows = [
            DirectoryScrollReferenceRow(id: ids[94], ordinal: 94, minY: 40, height: 44),
            DirectoryScrollReferenceRow(id: ids[95], ordinal: 95, minY: 84, height: 44),
            DirectoryScrollReferenceRow(id: ids[96], ordinal: 96, minY: 128, height: 44)
        ]
        let readerGeometry = DirectoryScrollGeometry(
            boundaryId: advanced.boundaryId,
            distance: advanced.distance,
            isPast: advanced.isPast,
            viewportLength: advanced.viewportLength,
            layoutSerial: advanced.layoutSerial,
            referenceRows: readerRows,
            visibleMissingId: ids[96],
            visibleMissingOrdinal: 96)
        Self.install(controller, rig: rig, geometry: readerGeometry, owner: owner)

        func movedReaderGeometry(_ shift: Double) -> DirectoryScrollGeometry {
            let moved = readerRows.map {
                DirectoryScrollReferenceRow(id: $0.id,
                                            ordinal: $0.ordinal,
                                            minY: $0.minY - shift,
                                            height: $0.height)
            }
            return DirectoryScrollGeometry(
                boundaryId: advanced.boundaryId,
                distance: advanced.distance,
                isPast: advanced.isPast,
                viewportLength: advanced.viewportLength,
                layoutSerial: advanced.layoutSerial,
                referenceRows: moved,
                visibleMissingId: ids[96],
                visibleMissingOrdinal: 96)
        }

        controller.inputEnded()
        controller.inertiaBegan(offsetY: 500)
        Self.install(controller, rig: rig, geometry: movedReaderGeometry(6), owner: owner)
        let second = try #require(controller.inertiaFrame(offsetY: 506),
                                  "tiny toward-end inertia at the reader produced no request")
        #expect(await second.value == true)
        // The exact billed ids start at the witnessed far row, never at
        // the older first gap — no backfill of rows 60..<96 in this batch.
        #expect(rig.rowCalls.count == 2)
        let billed = try #require(rig.rowCalls.last?.ids)
        #expect(billed.first == ids[96],
                "tiny inertia must target the witnessed missing reader row")
        #expect(!billed.contains(ids[60]),
                "the older first gap must not be backfilled by this batch")
        try rig.expectLoadedRows(upTo: 60)
        for id in billed {
            #expect(rig.model.workerRow(sessionId: SID, taskId: id) != nil,
                    "billed row \(id) missing after the tiny-inertia batch")
        }
        controller.inertiaEnded()
        print("worker tiny-inertia billed=\(billed.count) first=\(billed.first ?? "-")")
    }

    // MARK: - A superseded queued claim does not spend the gesture budget

    @MainActor
    @Test func supersededQueuedClaimDoesNotSpendTouchBudget() async throws {
        let rig = try WorkerWindowRig(count: 121)
        try await rig.connect()
        let owner = "worker-scroll-superseded"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }
        let ids = rig.ids

        let nearOne = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 30,
                                                 distance: 120)
        Self.install(controller, rig: rig, geometry: nearOne, owner: owner)
        controller.inputBegan()
        let queued = try #require(controller.inputChanged(translation: -24),
                                  "near toward-end pan produced no scoped request")
        // The manual load owns the in-flight slot first; the queued claim
        // is superseded, runs nothing and charges no budget.
        await rig.model.loadMoreWorkerRows(sessionId: SID)
        #expect(await queued.value == false,
                "superseded queued claim must report it did not run")
        #expect(rig.rowCalls.map(\.ids) == [Array(ids[30..<60])],
                "exactly one real fetch, from the manual load")
        try rig.expectLoadedRows(upTo: 60)

        // The same continuing gesture still has its full real budget.
        let nearTwo = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 60,
                                                 distance: 100)
        Self.install(controller, rig: rig, geometry: nearTwo, owner: owner)
        let second = try #require(controller.inputChanged(translation: -48))
        #expect(await second.value == true)
        #expect(rig.rowCalls.last?.ids == Array(ids[60..<90]))

        let nearThree = try Self.syntheticGeometry(rig: rig,
                                                   boundaryIndex: 90,
                                                   distance: 80)
        Self.install(controller, rig: rig, geometry: nearThree, owner: owner)
        let third = try #require(controller.inputChanged(translation: -72))
        #expect(await third.value == true)
        #expect(rig.rowCalls.last?.ids == Array(ids[90..<120]))

        let nearFour = try Self.syntheticGeometry(rig: rig,
                                                  boundaryIndex: 120,
                                                  distance: 60)
        Self.install(controller, rig: rig, geometry: nearFour, owner: owner)
        #expect(controller.inputChanged(translation: -96) == nil,
                "third automatic page of the gesture must be refused")

        #expect(rig.rowCalls.map(\.ids) == [Array(ids[30..<60]),
                                            Array(ids[60..<90]),
                                            Array(ids[90..<120])],
                "one manual plus exactly two real touch pages")
        try rig.expectLoadedRows(upTo: 120)
        print("worker superseded-queued budget respected, wire=\(rig.rowCalls.map(\.ids.count))")
    }
}

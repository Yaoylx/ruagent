import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// Resident tests of the production DirectoryScrollController wired to the
/// real SessionWindowRig. Geometry is explicitly synthetic: rows are stamped
/// at cumulative variable heights, the viewport is positioned so the
/// production DirectoryScrollMeasurement.measure yields the intended
/// distance, and the stamp is the model's actual directoryLayoutStamps value.
/// The boundary id is always the model's cached first-gap boundary, never a
/// catalog scan.
@Suite struct DirectoryScrollTests {

    // MARK: - Native path and measurement threshold

    @Test func nativePathAndMeasurementThresholds() {
        #expect(DirectoryScrollNativePath.boundaryItemIndex(
            anchorOrdinal: 17,
            anchorItem: 17,
            boundaryOrdinal: 42,
            sessionCount: 121,
            sectionItemCount: 121) == 42)
        #expect(DirectoryScrollNativePath.boundaryItemIndex(
            anchorOrdinal: 17,
            anchorItem: 17,
            boundaryOrdinal: 42,
            sessionCount: 121,
            sectionItemCount: 122) == 42)
        #expect(DirectoryScrollNativePath.boundaryItemIndex(
            anchorOrdinal: 17,
            anchorItem: 17,
            boundaryOrdinal: 42,
            sessionCount: 121,
            sectionItemCount: 120) == nil)
        #expect(DirectoryScrollNativePath.boundaryItemIndex(
            anchorOrdinal: 17,
            anchorItem: 18,
            boundaryOrdinal: 42,
            sessionCount: 121,
            sectionItemCount: 122) == nil)

        let viewport = CGRect(x: 0, y: 100, width: 320, height: 100)
        func measurement(boundaryMinY: Double) -> DirectoryScrollGeometry {
            let result = DirectoryScrollMeasurement.measure(
                viewport: viewport,
                boundary: CGRect(x: 0, y: boundaryMinY, width: 320, height: 20),
                preceding: nil)
            return DirectoryScrollGeometry(
                boundaryId: "boundary",
                distance: result.distance,
                isPast: result.isPast,
                viewportLength: 100,
                layoutSerial: 0)
        }

        let gap99 = measurement(boundaryMinY: 299)
        #expect(gap99.distance == 99)
        #expect(gap99.isNearEnd)

        let gap100 = measurement(boundaryMinY: 300)
        #expect(gap100.distance == 100)
        #expect(!gap100.isNearEnd)

        let gap101 = measurement(boundaryMinY: 301)
        #expect(gap101.distance == 101)
        #expect(!gap101.isNearEnd)

        let past = measurement(boundaryMinY: 79)
        #expect(past.isPast)
        #expect(!past.isNearEnd)
    }

    // MARK: - Reusable helpers

    /// Stamps rows 0...boundaryIndex at variable heights and positions the
    /// viewport so measure() reports exactly `distance` for the boundary row.
    /// Returns the production geometry for the model's current first-gap id.
    @MainActor
    static func syntheticGeometry(rig: SessionWindowRig,
                                  boundaryIndex: Int,
                                  distance: Double,
                                  viewportLength: Double = 800) throws -> DirectoryScrollGeometry {
        let boundaryId = try #require(rig.model.sessionDirectoryBoundaries[PK]?.rowId,
                                      "model has no cached first-gap boundary")
        #expect(boundaryId == rig.ids[boundaryIndex],
                "cached boundary \(boundaryId) != expected row \(boundaryIndex)")
        // Explicitly synthetic variable-height layout: height varies per row.
        func height(_ index: Int) -> Double { Double(44 + (index % 6) * 9) }
        var frames: [CGRect] = []
        var y = 0.0
        for index in 0...boundaryIndex {
            frames.append(CGRect(x: 0, y: y, width: 390, height: height(index)))
            y += height(index)
        }
        let boundaryFrame = frames[boundaryIndex]
        let precedingFrame = boundaryIndex > 0 ? frames[boundaryIndex - 1] : nil
        // Viewport maxY sits exactly `distance` before the boundary top.
        let viewport = CGRect(x: 0,
                              y: boundaryFrame.minY - distance - viewportLength,
                              width: 390,
                              height: viewportLength)
        let measured = DirectoryScrollMeasurement.measure(viewport: viewport,
                                                          boundary: boundaryFrame,
                                                          preceding: precedingFrame)
        let serial = rig.model.directoryLayoutStamps[PK] ?? 0
        return DirectoryScrollGeometry(boundaryId: boundaryId,
                                       distance: measured.distance,
                                       isPast: measured.isPast,
                                       viewportLength: viewportLength,
                                       layoutSerial: serial)
    }

    @MainActor
    static func install(_ controller: DirectoryScrollController,
                        rig: SessionWindowRig,
                        geometry: DirectoryScrollGeometry?,
                        owner: String,
                        allowed: Bool = true) {
        controller.updateGeometry(geometry,
                                  serial: rig.model.directoryLayoutStamps[PK] ?? 0,
                                  interactionAllowed: allowed,
                                  surfaceOwner: owner)
    }

    @MainActor
    func makeController(rig: SessionWindowRig,
                        owner: String) async throws -> DirectoryScrollController {
        rig.model.claimProjectSurface(projectKey: PK, owner: owner)
        await rig.enter()
        return DirectoryScrollController(model: rig.model, projectKey: PK)
    }


    // MARK: - 1. Real pan/inertia budget over a 121-row directory

    @MainActor
    @Test func panAndInertiaConsumeExactlyTwoPagesWithExactIds() async throws {
        let rig = try SessionWindowRig(count: 121)
        try await rig.connect()
        let owner = "scroll-owner-one"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }

        let ids = rig.ids
        #expect(ids.count == 121)
        #expect(rig.listCalls.isEmpty, "initial window must not page")

        // Idle layout alone, far geometry and upward movement are pure
        // layout/input noise: zero demand, zero calls, nil tasks.
        let farGeometry = try Self.syntheticGeometry(rig: rig,
                                                     boundaryIndex: 30,
                                                     distance: 5000)
        Self.install(controller, rig: rig, geometry: farGeometry, owner: owner)
        controller.inputBegan()
        #expect(controller.inputChanged(translation: 12) == nil,
                "upward (away-from-end) pan must not request")
        #expect(controller.inputChanged(translation: -12) == nil,
                "far boundary must not request")
        #expect(rig.listCalls.isEmpty, "pure layout/upward/far caused a fetch")

        // Actual pan to the near threshold reaches exactly rows 30..<60.
        // Its translation is more negative than the final far-pan translation,
        // so the toward-end delta is relative to that preceding input position.
        let nearOne = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 30,
                                                 distance: 120)
        Self.install(controller, rig: rig, geometry: nearOne, owner: owner)
        let first = try #require(controller.inputChanged(translation: -24),
                                 "near toward-end pan produced no scoped request")
        #expect(await first.value == true, "first automatic page did not load")
        #expect(rig.listCalls.count == 1)
        #expect(rig.listCalls.last?.ids == Array(ids[30..<60]),
                "first page ids must be exactly rows 30..<60")
        #expect(rig.listCalls.last?.project == PK)
        try rig.expectLoadedRows(upTo: 60)
        let row30 = try #require(rig.model.sessionSummary(for: ids[30]))
        #expect(row30.title == "directory row 30")
        #expect(row30.status.rawValue == "active")
        // Same-geometry continued pan cannot re-consume: height/head install
        // of the just-loaded rows is not new demand.
        #expect(controller.inputChanged(translation: -36) == nil,
                "same boundary after consumption must not re-request")
        #expect(rig.listCalls.count == 1)

        // The boundary genuinely advances to row 60; a real next-frame native
        // deceleration fact after inputEnded reaches rows 60..<90. The native
        // offset is corroborated by the same visible rows moving upward.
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
        #expect(rig.listCalls.count == 2)
        #expect(rig.listCalls.last?.ids == Array(ids[60..<90]),
                "second page ids must be exactly rows 60..<90")
        try rig.expectLoadedRows(upTo: 90)
        let row89 = try #require(rig.model.sessionSummary(for: ids[89]))
        #expect(row89.title == "directory row 89")
        #expect(row89.status.rawValue == "stopped")

        // Continuing later motion in the same gesture refuses a third page.
        let nearThree = try Self.syntheticGeometry(rig: rig,
                                                   boundaryIndex: 90,
                                                   distance: 80)
        Self.install(controller, rig: rig, geometry: nearThree, owner: owner)
        #expect(controller.inertiaFrame(offsetY: 404) == nil,
                "third page in one gesture must be refused")
        #expect(rig.listCalls.count == 2, "refused third page still fetched")
        controller.inertiaEnded()

        print("pan-inertia pages=\(rig.listCalls.count) first=\(ids[30]) second=\(ids[60]) refusedBoundary=\(ids[90]) loaded=90/121")
    }

    // MARK: - 1.5 A superseded queued claim does not spend the gesture's real budget

    @MainActor
    @Test func supersededQueuedClaimDoesNotSpendTouchBudget() async throws {
        let rig = try SessionWindowRig(count: 121)
        try await rig.connect()
        let owner = "scroll-owner-superseded"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }

        let ids = rig.ids
        #expect(ids.count == 121)

        // A real toward-end pan near row 30 produces the queued scoped task.
        let nearOne = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 30,
                                                 distance: 120)
        Self.install(controller, rig: rig, geometry: nearOne, owner: owner)
        controller.inputBegan()
        let queued = try #require(controller.inputChanged(translation: -24),
                                  "near toward-end pan produced no scoped request")
        // The explicit manual load is awaited immediately after obtaining the
        // queued task and always owns the in-flight slot first; the queued
        // automatic claim is superseded, runs nothing and charges no budget.
        await rig.model.loadMoreSessions(projectKey: PK)
        #expect(await queued.value == false,
                "superseded queued claim must report it did not run")
        #expect(rig.listCalls.map(\.ids) == [Array(ids[30..<60])],
                "exactly one real fetch, from the manual load, rows 30..<60")
        try rig.expectLoadedRows(upTo: 60)

        // The same continuing gesture near boundaries 60 and 90 still has its
        // full real budget: two genuine pages [60..<90], [90..<120], then the
        // third near 120 is refused.
        let nearTwo = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 60,
                                                 distance: 100)
        Self.install(controller, rig: rig, geometry: nearTwo, owner: owner)
        let second = try #require(controller.inputChanged(translation: -48),
                                  "continued pan at boundary 60 produced no scoped request")
        #expect(await second.value == true, "second page did not load")
        #expect(rig.listCalls.last?.ids == Array(ids[60..<90]))

        let nearThree = try Self.syntheticGeometry(rig: rig,
                                                   boundaryIndex: 90,
                                                   distance: 80)
        Self.install(controller, rig: rig, geometry: nearThree, owner: owner)
        let third = try #require(controller.inputChanged(translation: -72),
                                 "continued pan at boundary 90 produced no scoped request")
        #expect(await third.value == true, "third page did not load")
        #expect(rig.listCalls.last?.ids == Array(ids[90..<120]))

        let nearFour = try Self.syntheticGeometry(rig: rig,
                                                  boundaryIndex: 120,
                                                  distance: 60)
        Self.install(controller, rig: rig, geometry: nearFour, owner: owner)
        #expect(controller.inputChanged(translation: -96) == nil,
                "third automatic page of the gesture must be refused")

        #expect(rig.listCalls.map(\.ids) == [Array(ids[30..<60]),
                                             Array(ids[60..<90]),
                                             Array(ids[90..<120])],
                "exact window/calls: one manual plus two real touch pages")
        try rig.expectLoadedRows(upTo: 120)
        let row119 = try #require(rig.model.sessionSummary(for: ids[119]))
        #expect(row119.title == "directory row 119")
        #expect(rig.model.sessionSummary(for: ids[120]) == nil)
        #expect(rig.model.sessionOrder[PK]?.last == ids[120])
        #expect(ids.count == 121, "no row 121 exists beyond the last decoded row")

        print("superseded queued returned false, manual first then two continued real touch pages, wire=\(rig.listCalls.map(\.ids.count))")
    }

    // MARK: - 2. A stopped gesture cannot spend its second page after layout noise or reentry

    @MainActor
    @Test func stoppedGestureCannotSpendSecondPageAfterLayoutOrReentry() async throws {
        let rig = try SessionWindowRig(count: 121)
        try await rig.connect()
        let owner = "scroll-owner-stopped-gesture"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }

        let ids = rig.ids
        #expect(ids.count == 121)
        #expect(rig.listCalls.isEmpty)

        // The first genuine gesture reaches the real first-gap boundary at row
        // 30. The boundary is comfortably within one viewport length.
        let firstGeometry = try Self.syntheticGeometry(rig: rig,
                                                       boundaryIndex: 30,
                                                       distance: 120)
        Self.install(controller, rig: rig, geometry: firstGeometry, owner: owner)
        controller.inputBegan()
        #expect(controller.inputChanged(translation: 0) == nil)
        #expect(controller.inputChanged(translation: 11) == nil)
        let first = try #require(controller.inputChanged(translation: -24),
                                 "first toward-end gesture produced no scoped request")
        #expect(await first.value == true, "first automatic page did not load")
        #expect(rig.listCalls.count == 1)
        #expect(rig.listCalls.last?.ids == Array(ids[30..<60]),
                "first page ids must be exactly rows 30..<60")
        try rig.expectLoadedRows(upTo: 60)

        // Advance the real cached boundary to row 60, then end the touch. The
        // next frame reports that native deceleration is unavailable, closing
        // the gesture without spending its second page.
        let secondGeometry = try Self.syntheticGeometry(rig: rig,
                                                        boundaryIndex: 60,
                                                        distance: 100)
        Self.install(controller, rig: rig, geometry: secondGeometry, owner: owner)
        controller.inputEnded()
        controller.inertiaUnavailable()

        // Layout-only churn around the same boundary—changed measured lengths
        // and viewport rectangles—must not reopen the finished gesture or rearm
        // either touch-input or inertia consumption.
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
        #expect(rig.listCalls.count == 1,
                "layout noise or reentry spent the stopped gesture's second page")

        // A genuinely fresh touch may spend exactly that second page. Negative
        // translation positions produce positive toward-end progress only as
        // they become more negative.
        Self.install(controller, rig: rig, geometry: secondGeometry, owner: owner)
        controller.inputBegan()
        #expect(controller.inputChanged(translation: 0) == nil)
        #expect(controller.inputChanged(translation: 10) == nil)
        let second = try #require(controller.inputChanged(translation: -22),
                                  "fresh toward-end gesture produced no scoped request")
        #expect(await second.value == true, "second automatic page did not load")
        #expect(rig.listCalls.count == 2)
        #expect(rig.listCalls.last?.ids == Array(ids[60..<90]),
                "second page ids must be exactly rows 60..<90")
        #expect(controller.inputChanged(translation: -34) == nil,
                "same fresh gesture must not spend another page immediately")
        #expect(rig.listCalls.count == 2, "fresh gesture produced more than the second page")
        controller.inputEnded()

        // A real refresh reports a new layout window whose first unconsumed
        // boundary coincides with row 90. Replaying the old layout serial must
        // be ignored even when accompanied by input.
        let oldSerial = rig.model.directoryLayoutStamps[PK] ?? 0
        let oldGeometry = try Self.syntheticGeometry(rig: rig,
                                                     boundaryIndex: 90,
                                                     distance: 96)
        controller.updateGeometry(oldGeometry,
                                  serial: oldSerial,
                                  interactionAllowed: true,
                                  surfaceOwner: owner)

        await rig.model.refreshCatalog()
        let refreshedSerial = rig.model.directoryLayoutStamps[PK] ?? 0
        #expect(refreshedSerial != oldSerial,
                "actual refresh did not report a new layout serial")
        let refreshedGeometry = try Self.syntheticGeometry(rig: rig,
                                                           boundaryIndex: 90,
                                                           distance: 96)
        controller.updateGeometry(oldGeometry,
                                  serial: oldSerial,
                                  interactionAllowed: true,
                                  surfaceOwner: owner)
        controller.inputBegan()
        #expect(controller.inputChanged(translation: -8) == nil,
                "stale serial must not request on initial input")
        #expect(controller.inputChanged(translation: -26) == nil,
                "stale serial must not request on toward-end progress")
        #expect(rig.listCalls.count == 2,
                "old serial for a coincident boundary still caused a fetch")
        controller.inputEnded()

        // The same boundary and geometry become usable only with the newly
        // reported serial, allowing a fresh user scroll to reach rows 90..<120.
        Self.install(controller, rig: rig, geometry: refreshedGeometry, owner: owner)
        controller.inputBegan()
        #expect(controller.inputChanged(translation: 0) == nil)
        let refreshedPage = try #require(controller.inputChanged(translation: -23),
                                         "correct refreshed serial did not permit scrolling")
        #expect(await refreshedPage.value == true,
                "refreshed-window automatic page did not load")
        #expect(rig.listCalls.count == 3)
        #expect(rig.listCalls.last?.ids == Array(ids[90..<120]),
                "refreshed page ids must be exactly rows 90..<120")
        controller.inputEnded()

        print("stopped-gesture pages=\(rig.listCalls.count) first=\(ids[30]) second=\(ids[60]) refreshed=\(ids[90]) oldSerial=\(oldSerial) refreshedSerial=\(refreshedSerial)")
    }

    // MARK: - 3. Occlusion blocks the second page; manual paging and failure stickiness

    @MainActor
    @Test func occlusionStopsAutomaticButManualAndFailureRulesHold() async throws {
        let rig = try SessionWindowRig(count: 61)
        try await rig.connect()
        let owner = "scroll-owner-two"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }
        let ids = rig.ids

        // First real page through the actual pan seam.
        let nearOne = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 30,
                                                 distance: 100)
        Self.install(controller, rig: rig, geometry: nearOne, owner: owner)
        controller.inputBegan()
        let first = try #require(controller.inputChanged(translation: -20))
        #expect(await first.value == true)
        #expect(rig.listCalls.count == 1)
        try rig.expectLoadedRows(upTo: 60)

        // Occlusion / surface stop before the second page: interaction is
        // disallowed, so continued input produces no scoped request at all.
        let nearTwo = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 60,
                                                 distance: 90)
        Self.install(controller, rig: rig, geometry: nearTwo, owner: owner, allowed: false)
        #expect(controller.inputChanged(translation: -32) == nil,
                "occluded surface must not accept demand")
        #expect(rig.listCalls.count == 1, "occlusion caused a fetch")
        #expect(rig.model.sessionSummary(for: ids[60]) == nil,
                "final row loaded despite occlusion")

        // Manual paging is deliberately unrestricted by automatic edge state:
        // the remaining 30+1st row (a partial 1-row slice) still loads.
        await rig.model.loadMoreSessions(projectKey: PK)
        #expect(rig.listCalls.count == 2)
        #expect(rig.listCalls.last?.ids == [ids[60]],
                "manual remainder must be exactly the single final row")
        try rig.expectLoadedRows(upTo: 61)
        #expect(rig.model.sessionDirectoryComplete[PK] == true)
        print("occlusion-manual finalId=\(ids[60]) listCalls=\(rig.listCalls.count)")

        // Failure stickiness in a fresh small directory: the producer route
        // throws for the paging read, so producer attempts outnumber the
        // successful listCalls, and scrolling never retries the failure.
        let failRig = try SessionWindowRig(count: 45)
        try await failRig.connect()
        let failOwner = "scroll-owner-fail"
        let failController = try await makeController(rig: failRig, owner: failOwner)
        defer { failController.detach() }
        let failIds = failRig.ids
        let producerAttempts = UnsafeBox(0)
        let observedMessages = UnsafeBox<[String]>([])
        failRig.harness.factory.connection(0).errorRoute = { method, _ in
            guard method == "session/list" else { return nil }
            producerAttempts.set(producerAttempts.value + 1)
            observedMessages.set(observedMessages.value + ["directory page original"])
            return rpcError(message: "directory page original", dataCode: "PAGE_ERR")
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
        #expect(observedMessages.value == ["directory page original"])
        #expect(failRig.listCalls.isEmpty,
                "the errored request throws before route instrumentation")
        #expect(failRig.model.projectListErrors[PK]?.contains("directory page original") == true,
                "failed page must retain the original project error")
        #expect(failRig.model.sessionSummary(for: failIds[30]) == nil,
                "failed boundary row has a body")
        // A genuinely new pan after the failed page is never automatically retried.
        failController.inputEnded()
        let failRetry = try Self.syntheticGeometry(rig: failRig,
                                                   boundaryIndex: 30,
                                                   distance: 90)
        Self.install(failController, rig: failRig, geometry: failRetry, owner: failOwner)
        failController.inputBegan()
        #expect(failController.inputChanged(translation: -16) == nil,
                "failed page must not be retried by a new pan")
        #expect(producerAttempts.value == 1, "scroll retried a failed page")
        #expect(failRig.listCalls.isEmpty, "new pan issued another request attempt")
        print("failure-stickiness producerAttempts=\(producerAttempts.value) successListCalls=\(failRig.listCalls.count) boundary=\(failIds[30])")
    }

    // MARK: - 3. Parked automatic request is fenced by leave/re-enter

    @MainActor
    @Test func parkedAutomaticRequestIsFencedAcrossSurfaceReenter() async throws {
        let rig = try SessionWindowRig(count: 61)
        try await rig.connect()
        let owner = "scroll-owner-gate"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }
        let ids = rig.ids

        let connection = rig.harness.factory.connection(0)
        connection.gate("session/list")
        var gated = true
        defer {
            if gated { connection.ungate("session/list") }
        }

        // Park the actual automatic request inside the gated session/list.
        let attemptsBeforeParked = rig.listCalls.count
        let cursor = rig.harness.log.cursor()
        let near = try Self.syntheticGeometry(rig: rig,
                                              boundaryIndex: 30,
                                              distance: 100)
        Self.install(controller, rig: rig, geometry: near, owner: owner)
        controller.inputBegan()
        let parked = try #require(controller.inputChanged(translation: -20),
                                  "no scoped automatic request was dispatched")
        try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/list" && $0.stage == "parked"
        } != nil, "automatic page never reached the gate")

        // Leave the surface and re-enter the same project with the same ids
        // under a new owner; the re-entry revalidates once and rows stay.
        rig.model.endProjectSurface(projectKey: PK, owner: owner)
        let newOwner = "scroll-owner-gate-new"
        rig.model.claimProjectSurface(projectKey: PK, owner: newOwner)
        await rig.enter()
        #expect(rig.model.sessionOrder[PK] == ids, "same ids must survive re-entry")

        // Release the old answer exactly once via the defer-path ungate.
        connection.ungate("session/list")
        gated = false
        _ = await parked.value

        // The old gated request may still reach the responder after leave;
        // count that attempted batch distinctly from installation.
        #expect(rig.listCalls.count == attemptsBeforeParked + 1,
                "stale gated request was not the single attempted page")
        #expect(rig.listCalls.last?.ids == Array(ids[30..<60]),
                "stale gated page must request exactly rows 30..<60")
        #expect(rig.listCalls.last?.project == PK)
        #expect(rig.model.sessionSummary(for: ids[30]) == nil,
                "stale page installed row 30 after re-entry")

        // The new owner can genuinely read: a fresh real pan pages rows 30..<60.
        let newController = DirectoryScrollController(model: rig.model, projectKey: PK)
        defer { newController.detach() }
        let newNear = try Self.syntheticGeometry(rig: rig,
                                                 boundaryIndex: 30,
                                                 distance: 100)
        Self.install(newController, rig: rig, geometry: newNear, owner: newOwner)
        newController.inputBegan()
        let fresh = try #require(newController.inputChanged(translation: -20),
                                 "new owner pan produced no scoped request")
        #expect(await fresh.value == true, "new owner page did not load")
        #expect(rig.listCalls.count == attemptsBeforeParked + 2)
        #expect(rig.listCalls.last?.ids == Array(ids[30..<60]))
        #expect(rig.listCalls.last?.project == PK)
        try rig.expectLoadedRows(upTo: 60)
        let freshRow30 = try #require(rig.model.sessionSummary(for: ids[30]))
        #expect(freshRow30.title == "directory row 30")
        #expect(freshRow30.status.rawValue == "active")
        print("gate-fence reentryIds=\(ids.count) attempted=\(rig.listCalls.count) installed=60 firstNew=\(ids[30])")
    }

    // MARK: - 4. Native accessibility scrolling directions and acceptance

    @MainActor
    @Test func nativeAccessibilityScrollAcceptedRejectedAndOtherDirection() async throws {
        let rig = try SessionWindowRig(count: 61)
        try await rig.connect()
        let owner = "scroll-owner-accessibility"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }
        let ids = rig.ids

        let accepted = UnsafeBox(true)
        let performedEdges = UnsafeBox<[DirectoryScrollEdge]>([])
        controller.nativeScrollPerformer = { edge in
            performedEdges.set(performedEdges.value + [edge])
            return accepted.value
        }

        #expect(controller.voiceOverScrollAction(.top) == true,
                "accepted opposite-direction native scroll must be reported")
        #expect(rig.listCalls.isEmpty,
                "opposite-direction native scroll must not page")

        accepted.set(false)
        #expect(controller.voiceOverScrollAction(.bottom) == false,
                "rejected native bottom scroll must be reported")
        #expect(rig.listCalls.isEmpty,
                "rejected native bottom scroll must not page")

        let near = try Self.syntheticGeometry(rig: rig,
                                              boundaryIndex: 30,
                                              distance: 100)
        Self.install(controller, rig: rig, geometry: near, owner: owner)
        accepted.set(true)
        #expect(controller.voiceOverScrollAction(.bottom) == true,
                "accepted native bottom scroll must be reported")

        let row59Installed = await awaitPublished(
            "native accessibility page installed row 59",
            rig.model.$sessionRowsById,
            deadlineNs: 2_000_000_000
        ) { rowsById in
            rowsById[ids[59]]?.title == "directory row 59"
        }
        try #require(row59Installed)
        #expect(row59Installed)
        #expect(performedEdges.value == [.top, .bottom, .bottom])
        #expect(rig.listCalls.count == 1)
        #expect(rig.listCalls.last?.ids == Array(ids[30..<60]),
                "native accessibility page must request exactly rows 30..<60")
        try rig.expectLoadedRows(upTo: 60)
        let row30 = try #require(rig.model.sessionSummary(for: ids[30]))
        #expect(row30.title == "directory row 30")
        #expect(row30.status.rawValue == "active")
    }

    // MARK: - 2. Tiny inertia follows the visible far reader, not the older gap

    @MainActor
    @Test func tinyInertiaTargetsVisibleMissingReaderWithoutBackfillingEarlierGap() async throws {
        let rig = try SessionWindowRig(count: 121)
        try await rig.connect()
        let owner = "scroll-owner-visible-missing"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }
        let ids = rig.ids

        let firstGeometry = try Self.syntheticGeometry(rig: rig,
                                                       boundaryIndex: 30,
                                                       distance: 120)
        Self.install(controller, rig: rig, geometry: firstGeometry, owner: owner)
        controller.inputBegan()
        let first = try #require(controller.inputChanged(translation: -24),
                                 "initial toward-end pan produced no scoped request")
        #expect(await first.value == true)
        #expect(rig.listCalls.map(\.ids) == [Array(ids[30..<60])])
        try rig.expectLoadedRows(upTo: 60)

        // The first boundary is still row 60, but the mounted reader position is
        // far ahead at missing row 96. Row samples and the visible-missing fact
        // are explicit host geometry, not UIKit state.
        let advanced = try Self.syntheticGeometry(rig: rig,
                                                  boundaryIndex: 60,
                                                  distance: 120)
        let readerRows = [
            DirectoryScrollReferenceRow(id: ids[94],
                                        ordinal: 94,
                                        minY: 40,
                                        height: 44),
            DirectoryScrollReferenceRow(id: ids[95],
                                        ordinal: 95,
                                        minY: 84,
                                        height: 44),
            DirectoryScrollReferenceRow(id: ids[96],
                                        ordinal: 96,
                                        minY: 128,
                                        height: 44)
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

        func movedReaderGeometry(_ shift: Double,
                                 rows suppliedRows: [DirectoryScrollReferenceRow]? = nil) -> DirectoryScrollGeometry {
            let moved = (suppliedRows ?? readerRows).map {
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
        controller.inertiaBegan(offsetY: 0)
        Self.install(controller, rig: rig, geometry: movedReaderGeometry(-0.125), owner: owner)
        #expect(controller.inertiaFrame(offsetY: -0.125) == nil,
                "tiny reverse inertia must not request")
        #expect(controller.inertiaFrame(offsetY: 0) == nil,
                "a no-progress native inertia sample must not request")

        // Raw positive native displacement with no overlapping mounted row is
        // not motion evidence; neither is opposite movement of overlapping rows.
        let disjointRows = [0, 1].map {
            DirectoryScrollReferenceRow(id: ids[$0], ordinal: $0, minY: 40 + Double($0) * 44, height: 44)
        }
        Self.install(controller, rig: rig,
                     geometry: movedReaderGeometry(0, rows: disjointRows),
                     owner: owner)
        #expect(controller.inertiaFrame(offsetY: 0.125) == nil,
                "positive native offset without overlapping rows must not request")
        Self.install(controller, rig: rig, geometry: movedReaderGeometry(0), owner: owner)
        controller.inertiaBegan(offsetY: 0)
        Self.install(controller, rig: rig, geometry: movedReaderGeometry(-0.25), owner: owner)
        #expect(controller.inertiaFrame(offsetY: 0.25) == nil,
                "positive native offset with opposite visible-row motion must not request")
        #expect(rig.listCalls.count == 1)

        Self.install(controller, rig: rig, geometry: movedReaderGeometry(0), owner: owner)
        controller.inertiaBegan(offsetY: 0)
        var second: Task<Bool, Never>?
        for step in 1...16 {
            Self.install(controller,
                         rig: rig,
                         geometry: movedReaderGeometry(Double(step) * 0.125),
                         owner: owner)
            if let task = controller.inertiaFrame(offsetY: Double(step) * 0.125) {
                second = task
                break
            }
        }
        let secondTask = try #require(second,
                                      "cumulative tiny forward inertia produced no scoped request")
        #expect(await secondTask.value == true)
        controller.inertiaEnded()

        let expectedFirst = Array(ids[30..<60])
        let expectedSecond = Array(ids[96..<121])
        #expect(rig.listCalls.map(\.ids) == [expectedFirst, expectedSecond],
                "visible reader target must be exactly rows 96..<121 with no additional page")
        #expect(rig.listCalls.allSatisfy { $0.project == PK })
        #expect(!rig.listCalls.map(\.ids).contains(Array(ids[60..<90])),
                "the earlier first-gap range must not be backfilled accidentally")
        let expectedTarget = try SessionWindowRig.expectedSummary(rig.dataset.value[96])
        #expect(rig.model.sessionSummary(for: ids[96]) == expectedTarget)
        print("tiny-inertia visibleMissing=\(ids[96]) calls=\(rig.listCalls.count) target=\(expectedTarget.title)")
    }

    // MARK: - Disjoint inertia screen corroboration

    @MainActor
    @Test func disjointInertiaScreenUsesCorroboratedMeasuredTravelBeforeStop() async throws {
        let rig = try SessionWindowRig(count: 121)
        try await rig.connect()
        let owner = "scroll-owner-disjoint-inertia"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }
        let ids = rig.ids

        let firstGeometry = try Self.syntheticGeometry(rig: rig,
                                                       boundaryIndex: 30,
                                                       distance: 120,
                                                       viewportLength: 360)
        Self.install(controller, rig: rig, geometry: firstGeometry, owner: owner)
        controller.inputBegan()
        let first = try #require(controller.inputChanged(translation: -24),
                                 "initial toward-end pan produced no scoped request")
        #expect(await first.value == true)
        #expect(rig.listCalls.map(\.ids) == [Array(ids[30..<60])])
        try rig.expectLoadedRows(upTo: 60)

        let advanced = try Self.syntheticGeometry(rig: rig,
                                                  boundaryIndex: 60,
                                                  distance: 120,
                                                  viewportLength: 360)

        func rows(_ travel: Double,
                  corruptHeight: Bool = false) -> [DirectoryScrollReferenceRow] {
            (84...101).map { ordinal in
                DirectoryScrollReferenceRow(
                    id: ids[ordinal],
                    ordinal: ordinal,
                    minY: Double(ordinal - 90) * 60 - travel,
                    height: corruptHeight && ordinal == 97 ? 61 : 60)
            }
        }

        func geometry(_ travel: Double,
                      corruptHeight: Bool = false,
                      targetVisible: Bool = false) -> DirectoryScrollGeometry {
            DirectoryScrollGeometry(
                boundaryId: advanced.boundaryId,
                distance: advanced.distance,
                isPast: advanced.isPast,
                viewportLength: advanced.viewportLength,
                layoutSerial: advanced.layoutSerial,
                referenceRows: rows(travel, corruptHeight: corruptHeight),
                visibleMissingId: targetVisible ? ids[96] : nil,
                visibleMissingOrdinal: targetVisible ? 96 : nil)
        }

        Self.install(controller, rig: rig, geometry: geometry(0), owner: owner)
        controller.inputEnded()
        controller.inertiaBegan(offsetY: 0)

        Self.install(controller, rig: rig, geometry: geometry(-360), owner: owner)
        #expect(controller.inertiaFrame(offsetY: -360) == nil,
                "genuine reverse disjoint travel must remain quiet")
        #expect(rig.listCalls.count == 1)

        Self.install(controller, rig: rig, geometry: geometry(0), owner: owner)
        controller.inertiaBegan(offsetY: 0)
        Self.install(controller,
                     rig: rig,
                     geometry: geometry(360, corruptHeight: true, targetVisible: true),
                     owner: owner)
        #expect(controller.inertiaFrame(offsetY: 360) == nil,
                "an inconsistent common mounted row must contradict the leap")
        #expect(rig.listCalls.count == 1)

        Self.install(controller, rig: rig, geometry: geometry(0), owner: owner)
        controller.inertiaBegan(offsetY: 0)
        Self.install(controller,
                     rig: rig,
                     geometry: geometry(360, targetVisible: true),
                     owner: owner)
        let leap = try #require(controller.inertiaFrame(offsetY: 360),
                                "corroborated disjoint forward inertia produced no scoped request")
        #expect(await leap.value == true)
        controller.inertiaEnded()

        #expect(rig.listCalls.map(\.ids) == [Array(ids[30..<60]), Array(ids[96..<121])],
                "the stopped final inertia frame must read exactly rows 96..<121")
        let expectedTarget = try SessionWindowRig.expectedSummary(rig.dataset.value[96])
        #expect(rig.model.sessionSummary(for: ids[96]) == expectedTarget)
    }

    // MARK: - VoiceOver pending movement and tiny-offset paging

    @MainActor
    @Test func voiceOverPendingActionRequiresFreshMatchedMovement() async throws {
        let rig = try SessionWindowRig(count: 121)
        try await rig.connect()
        let owner = "vo-pending-movement"
        let controller = try await makeController(rig: rig, owner: owner)
        defer { controller.detach() }
        let ids = rig.ids
        let base = try Self.syntheticGeometry(rig: rig, boundaryIndex: 30, distance: 900)
        let settled = [0, 1].map {
            DirectoryScrollReferenceRow(id: ids[$0], ordinal: $0, minY: 120 + Double($0) * 54, height: Double(44 + ($0 % 6) * 9))
        }
        func copy(_ geometry: DirectoryScrollGeometry, _ distance: Double, _ rows: [DirectoryScrollReferenceRow]) -> DirectoryScrollGeometry {
            DirectoryScrollGeometry(boundaryId: geometry.boundaryId, distance: distance, isPast: geometry.isPast, viewportLength: geometry.viewportLength, layoutSerial: geometry.layoutSerial, referenceRows: rows)
        }
        Self.install(controller, rig: rig, geometry: copy(base, 900, settled), owner: owner)
        var forwarded = 0
        controller.nativeScrollPerformer = { edge in
            forwarded += 1
            return edge == .bottom && forwarded != 2
        }
        #expect(controller.voiceOverScrollAction(.bottom))
        Self.install(controller, rig: rig, geometry: copy(base, 60, settled), owner: owner)
        #expect(rig.listCalls.isEmpty)
        #expect(!controller.voiceOverScrollAction(.bottom))
        #expect(forwarded == 2)
        let moved = settled.map {
            DirectoryScrollReferenceRow(id: $0.id, ordinal: $0.ordinal, minY: $0.minY - 12, height: $0.height)
        }
        Self.install(controller, rig: rig, geometry: copy(base, 40, moved), owner: owner)
        #expect(rig.listCalls.isEmpty)

        let freshNear = copy(base, 50, settled)
        Self.install(controller, rig: rig, geometry: freshNear, owner: owner)
        #expect(controller.voiceOverScrollAction(.bottom))
        #expect(forwarded == 3)
        let firstInstalled = await awaitPublished("fresh near VO batch", rig.model.$sessionRowsById, deadlineNs: 1_000_000_000) {
            $0[ids[30]] != nil && $0[ids[31]] != nil
        }
        #expect(firstInstalled)
        #expect(rig.listCalls.map(\.ids) == [Array(ids[30..<60])])
        let expected31 = try SessionWindowRig.expectedSummary(rig.dataset.value[31])
        #expect(rig.model.sessionSummary(for: ids[31]) == expected31)
    }

    // MARK: - 5. Coalesced VoiceOver focus and accepted page in either order

    @MainActor
    @Test func voiceOverFocusAndAcceptedPageCoalesceInEitherOrder() async throws {
        for focusFirst in [false, true] {
            let rig = try SessionWindowRig(count: 121)
            try await rig.connect()
            let owner = focusFirst ? "vo-focus-first" : "vo-scroll-first"
            let controller = try await makeController(rig: rig, owner: owner)
            defer { controller.detach() }
            let ids = rig.ids
            let connection = rig.harness.factory.connection(0)
            connection.gate("session/list")
            defer { connection.ungate("session/list") }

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
                $0.method == "session/list" && $0.stage == "parked"
            } != nil)
            if focusFirst {
                #expect(controller.voiceOverScrollAction(.bottom))
            } else {
                controller.focusChanged(sessionId: ids[30])
                focusTask = controller.requestFocusedAutomaticPage(sessionId: ids[30])
            }
            connection.ungate("session/list")
            _ = await focusTask?.value
            let installed = await awaitPublished("coalesced VO batch",
                                                 rig.model.$sessionRowsById,
                                                 deadlineNs: 1_000_000_000) {
                $0[ids[30]] != nil && $0[ids[31]] != nil
            }
            #expect(installed)
            #expect(forwarded == 1)
            #expect(rig.listCalls.map(\.ids) == [Array(ids[30..<60])])
            #expect(rig.listCalls.allSatisfy { $0.project == PK })
            let row30 = try #require(rig.model.sessionSummary(for: ids[30]))
            #expect(row30.title == "directory row 30")
            print("resident VO coalesce focusFirst=\(focusFirst) forwards=\(forwarded) calls=\(rig.listCalls.count) first=\(ids[30])")
        }
    }

    // MARK: - Independent focused placeholders complete three exact batches

    @MainActor
    @Test func independentVisibleFocusCompletesThreeExactBatches() async throws {
        let rig = try SessionWindowRig(count: 121)
        try await rig.connect()
        let owner = "vo-independent-focus"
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
        #expect(rig.listCalls.map(\.ids) == expected,
                "independent focus batches must have exactly these sessionIds")
        #expect(rig.listCalls.allSatisfy { $0.project == PK })
        try rig.expectLoadedRows(upTo: 120)
        for boundary in [30, 60, 90] {
            let decoded = try #require(rig.model.sessionSummary(for: ids[boundary]))
            let expectedSummary = try SessionWindowRig.expectedSummary(rig.dataset.value[boundary])
            #expect(decoded == expectedSummary)
        }
        print("independent-focus batches=\(rig.listCalls.map(\.ids.count)) boundaries=\([ids[30], ids[60], ids[90]])")
    }
}

import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

struct SessionDirTrace: Equatable {
    var method: String
    var project: String?
    var rows: Int?
    var ids: [String]
}

@MainActor final class SessionWindowRig {
    static let pageSize = 30
    let harness = makeHarness()
    var model: AppModel { harness.model }
    let dataset: UnsafeBox<[JSONValue]>
    let calls = UnsafeBox<[SessionDirTrace]>([])
    let template: JSONValue

    init(count: Int) throws {
        template = try #require(try fixtureJSON("session-list-isolated.json").array?.first)
        dataset = UnsafeBox(try Self.makeDirectoryRows(count, template))
        let data = dataset, trace = calls, base = fixtureRoutes()
        let traceLock = NSLock()
        harness.factory.route = { method, params in
            let ids = params?["sessionIds"]?.array?.compactMap(\.string) ?? []
            let requested = params?["rows"]?.number.map(Int.init)
            if method == "session/window" || method == "session/list" {
                traceLock.lock()
                trace.set(trace.value + [SessionDirTrace(method: method,
                                                         project: params?["projectKey"]?.string,
                                                         rows: requested,
                                                         ids: ids)])
                traceLock.unlock()
            }
            switch method {
            case "session/window":
                let limit = min(requested ?? 0, data.value.count)
                return .object([
                    "ids": .array(data.value.compactMap { $0["id"] }),
                    "rows": .array(Array(data.value.prefix(limit)))
                ])
            case "session/list":
                return .array(ids.compactMap { id in data.value.first { $0["id"]?.string == id } })
            default:
                return base(method, params)
            }
        }
    }

    static func makeDirectoryRows(_ count: Int, _ source: JSONValue) throws -> [JSONValue] {
        guard case let .object(template) = source else { throw KernelError.invalidResponse }
        let statuses = ["active", "stopped"]
        let owners = ["none", "thisServer"]
        return (0..<count).map { index in
            var row = template
            let orderedMinutes = count - index
            row["id"] = .string(String(format: "11111111-0000-4000-8000-%012d", count - index))
            row["title"] = .string("directory row \(index)")
            row["updatedAt"] = .string(String(format: "2026-11-30T%02d:%02d:%02d.000Z",
                                              orderedMinutes / 60, orderedMinutes % 60, index % 60))
            row["status"] = .string(statuses[index % statuses.count])
            row["owner"] = .object(["kind": .string(owners[index % owners.count])])
            row["tags"] = .array([.string("tag-\(index)"), .string("parity-\(index % 2)")])
            return .object(row)
        }
    }

    static func expectedSummary(_ json: JSONValue) throws -> Wire.SessionSummary {
        try JSONDecoder().decode(Wire.SessionSummary.self,
                                 from: JSONEncoder().encode(json))
    }

    var ids: [String] { dataset.value.compactMap { $0["id"]?.string } }
    var windowCalls: [SessionDirTrace] { calls.value.filter { $0.method == "session/window" } }
    var listCalls: [SessionDirTrace] { calls.value.filter { $0.method == "session/list" } }

    func connect() async throws {
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        try #require(await awaitPublished("verified", model.$grantVerified) { $0.contains(PK) })
        await model.refreshCatalog()
    }

    func enter() async {
        await model.setProjectVisible(PK, true)
        await model.openProject(PK)
        await model.loadProjectConfig(PK)
    }

    /// Complete equality of every loaded row against the authoritative dataset.
    func expectLoadedRows(upTo loaded: Int, sourceLocation: SourceLocation = #_sourceLocation) throws {
        for index in 0..<min(loaded, dataset.value.count) {
            let row = dataset.value[index]
            let id = try #require(row["id"]?.string)
            let actual = try #require(model.sessionSummary(for: id),
                                      "missing body for row \(index) id \(id)",
                                      sourceLocation: sourceLocation)
            let expected = try Self.expectedSummary(row)
            #expect(actual == expected,
                    "row \(index) summary mismatch",
                    sourceLocation: sourceLocation)
        }
    }
}

@Suite struct SessionDirectoryTests {
@MainActor
@Test func manualSessionWindowThroughLastRow() async throws {
    for count in [0, 1, 30, 121] {
        let rig = try SessionWindowRig(count: count)
        try await rig.connect()
        await rig.enter()

        let ids = rig.ids
        #expect(rig.model.sessionOrder[PK] == ids, "count \(count): order mismatch")

        // Exactly one initial window fetch, project-scoped, no duplicate,
        // and no untargeted full session/list before manual paging.
        #expect(rig.windowCalls.count == 1, "count \(count): expected one window")
        #expect(rig.windowCalls.first?.project == PK)
        #expect(rig.windowCalls.first?.rows == SessionWindowRig.pageSize)
        #expect(rig.listCalls.isEmpty, "count \(count): premature session/list")
        for call in rig.calls.value {
            #expect(call.project == PK, "count \(count): read missing PK projectKey")
        }

        let initiallyLoaded = min(SessionWindowRig.pageSize, count)
        try rig.expectLoadedRows(upTo: initiallyLoaded)

        // Disjoint expected slices beyond the initially loaded window.
        var expectedSlices: [[String]] = []
        var cursor = initiallyLoaded
        while cursor < count {
            let end = min(cursor + SessionWindowRig.pageSize, count)
            expectedSlices.append(Array(ids[cursor..<end]))
            cursor = end
        }

        var loadedBoundary = initiallyLoaded
        for (pageIndex, slice) in expectedSlices.enumerated() {
            // Rows belonging to later pages must have no body yet.
            if loadedBoundary < count {
                let missingId = ids[min(loadedBoundary, count - 1)]
                #expect(rig.model.sessionSummary(for: missingId) == nil,
                        "count \(count): row \(loadedBoundary) loaded before its page")
            }
            let listBefore = rig.listCalls.count
            await rig.model.loadMoreSessions(projectKey: PK)
            #expect(rig.listCalls.count == listBefore + 1,
                    "count \(count): page \(pageIndex) expected exactly one session/list")
            let call = try #require(rig.listCalls.last)
            #expect(call.project == PK, "count \(count): page \(pageIndex) missing PK")
            #expect(!call.ids.isEmpty, "count \(count): nil/empty sessionIds full list")
            #expect(call.ids == slice,
                    "count \(count): page \(pageIndex) ids not the disjoint expected slice")
            loadedBoundary += slice.count
            try rig.expectLoadedRows(upTo: loadedBoundary)
        }

        if count > 0 {
            #expect(rig.model.sessionDirectoryComplete[PK] == true,
                    "count \(count): directory not complete after last row")
        }

        // Terminal actions: explicit extra paging must cost zero calls.
        let totalBefore = rig.calls.value.count
        await rig.model.loadMoreSessions(projectKey: PK)
        await rig.model.loadMoreSessions(projectKey: PK)
        #expect(rig.calls.value.count == totalBefore,
                "count \(count): additional calls after terminal paging")
        try rig.expectLoadedRows(upTo: count)

        let batchSizes = ([initiallyLoaded] + rig.listCalls.map(\.ids.count))
            .map(String.init)
            .joined(separator: ",")
        let boundaries = [31, 61, 91, 121]
            .filter { $0 <= count }
            .map { ordinal in
                let id = ids[ordinal - 1]
                guard let row = rig.model.sessionSummary(for: id) else {
                    return "\(ordinal):missing"
                }
                return "\(ordinal):\(row.id)|\(row.status.rawValue)|\(String(describing: row.owner))|\(row.updatedAt)"
            }
            .joined(separator: ",")
        print("session-window count=\(count) windowCalls=\(rig.windowCalls.count) listCalls=\(rig.listCalls.count) slices=\(expectedSlices.count) batches=\(batchSizes) boundaries=\(boundaries) firstID=\(ids.first ?? "-") lastID=\(ids.last ?? "-") boundary=\(loadedBoundary)")
    }
}

@MainActor
@Test func manualDirectoryFailureAndUserRetryAreOperationSpecific() async throws {
    let rig = try SessionWindowRig(count: 31)
    let failWindow = UnsafeBox(false)
    let failPage = UnsafeBox(false)
    let windowErrorCount = UnsafeBox(0)
    let pageErrorCount = UnsafeBox(0)
    // errorRoute is installed before the connection is minted; failures
    // therefore bypass the fixture route and are counted separately,
    // while successful requests remain exactly counted by rig trace.
    rig.harness.factory.errorRoute = { method, _ in
        if method == "session/window", failWindow.value {
            failWindow.set(false)
            windowErrorCount.set(windowErrorCount.value + 1)
            return rpcError(message: "window original failure", dataCode: "TEST_WINDOW")
        }
        if method == "session/list", failPage.value {
            failPage.set(false)
            pageErrorCount.set(pageErrorCount.value + 1)
            return rpcError(message: "page original failure", dataCode: "TEST_PAGE")
        }
        return nil
    }

    try await rig.connect()
    await rig.enter()
    #expect(rig.windowCalls.count == 1)
    #expect(rig.model.sessionOrder[PK]?.count == 31)
    try rig.expectLoadedRows(upTo: 30)

    // A warm re-entry reads a new window because hide invalidated the
    // prior read generation. Its forced business failure keeps the
    // server text verbatim and is ended only by the user retry entry.
    failWindow.set(true)
    await rig.model.setProjectVisible(PK, false)
    await rig.model.setProjectVisible(PK, true)
    await rig.model.openProject(PK)
    #expect(windowErrorCount.value == 1)
    #expect(rig.model.projectListErrors[PK] == "会话列表读取失败：window original failure")

    await rig.model.retryProjectDirectory(PK)
    #expect(rig.windowCalls.count == 2)
    #expect(windowErrorCount.value == 1)
    #expect(rig.model.projectListErrors[PK] == nil)
    #expect(rig.model.sessionOrder[PK] == rig.ids)
    try rig.expectLoadedRows(upTo: 30)

    // The next explicit page fails once. Nothing implicitly re-reads it;
    // the same id slice is retried only by the user's retry action.
    let expectedPage = Array(rig.ids[30..<31])
    failPage.set(true)
    await rig.model.loadMoreSessions(projectKey: PK)
    #expect(pageErrorCount.value == 1)
    #expect(rig.listCalls.isEmpty)
    #expect(rig.model.projectListErrors[PK] == "会话分页读取失败：page original failure")

    await rig.model.openProject(PK)
    #expect(pageErrorCount.value == 1)
    #expect(rig.listCalls.isEmpty, "failed page was implicitly retried")

    await rig.model.retryProjectDirectory(PK)
    #expect(rig.listCalls.count == 1)
    #expect(rig.listCalls.last?.ids == expectedPage)
    #expect(pageErrorCount.value == 1)
    #expect(rig.model.projectListErrors[PK] == nil)

    let landedId = try #require(expectedPage.first)
    let landed = try #require(rig.model.sessionSummary(for: landedId))
    let fixtureRow = try #require(rig.dataset.value.dropFirst(30).first)
    let expected = try SessionWindowRig.expectedSummary(fixtureRow)
    #expect(landed == expected)
    #expect(landed.updatedAt == expected.updatedAt)

    // Exact logical request counts: successful requests are traced by
    // the route and business failures are counted at errorRoute because
    // they never enter that route. The harness log remains the resident
    // connection log backing this exact one-request-per-attempt account.
    _ = rig.harness.log
    #expect(rig.windowCalls.count + windowErrorCount.value == 3)
    #expect(rig.listCalls.count + pageErrorCount.value == 2)
    #expect(rig.windowCalls.count == 2)
    #expect(rig.listCalls.count == 1)
    #expect(windowErrorCount.value == 1)
    #expect(pageErrorCount.value == 1)
}

@MainActor
@Test func confirmedCreationSurvivesEarlierEmptyWindow() async throws {
    let rig = try SessionWindowRig(count: 30)
    try await rig.connect()
    await rig.enter()

    await rig.model.setProjectVisible(PK, false)
    await rig.model.setProjectVisible(PK, true)

    let conn = rig.harness.factory.connection(0)
    let original = conn.route
    conn.route = { method, params in
        method == "session/window"
            ? .object(["ids": .array([]), "rows": .array([])])
            : original(method, params)
    }
    conn.gate("session/window")
    var releaseWindow = true
    defer {
        if releaseWindow { conn.ungate("session/window") }
    }

    let cursor = rig.harness.log.cursor()
    let openTask = Task { await rig.model.openProject(PK) }
    let parked = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "session/window" && $0.stage == "parked"
    })
    #expect(parked.stage == "parked")

    let originalIDs = rig.ids
    let authoritativeRow = try #require(try fixtureJSON("session-list.json").array?.first)
    let authoritative = try SessionWindowRig.expectedSummary(authoritativeRow)
    rig.dataset.set([authoritativeRow] + rig.dataset.value)
    #expect(rig.ids.first == authoritativeRow["id"]?.string)
    #expect(!originalIDs.contains(try #require(authoritativeRow["id"]?.string)))

    let prompt = "confirmed warm empty create"
    let confirmation = await rig.model.createSession(projectKey: PK, prompt: prompt)
    let createdId = try #require(confirmation?.sessionId)
    let created = try #require(rig.model.sessionSummary(for: createdId))

    #expect(confirmation?.summary == authoritative)
    #expect(created == authoritative)
    #expect(rig.model.sessionOrder[PK]?.first == createdId)
    #expect(rig.harness.log.count(of: "session/create") == 1)

    let targetedReads = rig.listCalls.filter { $0.ids == [createdId] }
    #expect(targetedReads.count == 1)
    let targeted = try #require(targetedReads.first)
    #expect(targeted.project == PK)
    #expect(targeted.rows == nil)
    print("pre-release create=\(createdId); targeted list ids=\(targeted.ids); parked windows use rows=0")

    conn.ungate("session/window")
    releaseWindow = false
    await openTask.value

    let surviving = try #require(rig.model.sessionSummary(for: createdId))
    #expect(surviving == authoritative)
    #expect(surviving == created)
    #expect(rig.model.sessionOrder[PK]?.first == createdId)
    #expect(rig.windowCalls.contains { $0.rows == 30 && $0.ids.isEmpty })
    #expect(rig.windowCalls.allSatisfy { $0.ids.isEmpty })
    #expect(rig.listCalls.filter { $0.rows == nil && $0.ids == [createdId] }.count == 1)
    print("post-release surviving title=\(surviving.title); window calls=\(rig.windowCalls.count); list calls=\(rig.listCalls.count)")
}

@MainActor
@Test func notifyScopedMembers() async throws {
    let rig = try SessionWindowRig(count: 35)
    try await rig.connect()
    await rig.enter()

    let initialIDs = try #require(rig.model.sessionOrder[PK])
    #expect(!initialIDs.isEmpty)

    var rows = rig.dataset.value
    guard case let .object(template) = rows[0] else {
        throw KernelError.invalidResponse
    }
    var inserted = template
    inserted["id"] = .string("22222222-0000-4000-8000-000000000001")
    inserted["title"] = .string("authoritative notify title")
    inserted["updatedAt"] = .string("2026-12-01T00:00:00.000Z")
    rows.insert(.object(inserted), at: 0)
    if rows.count > 3 {
        rows.swapAt(1, 3)
        rows.remove(at: 2)
    }
    rig.dataset.set(rows)

    let newId = try #require(inserted["id"]?.string)
    let visibleDatasetIDs = Set(rows.compactMap { row -> String? in
        guard row["status"]?.string != "archived" else { return nil }
        return row["id"]?.string
    })
    let retainedVisibleIDs = initialIDs.filter { visibleDatasetIDs.contains($0) }
    let firstRetained = try #require(retainedVisibleIDs.first)
    let secondRetained = try #require(retainedVisibleIDs.dropFirst().first)
    let expectedVisibleOrder = [newId] + retainedVisibleIDs
    rig.model.setVisibleSessionRows(projectKey: PK, ids: [firstRetained, secondRetained])

    let windowsBefore = rig.windowCalls.count
    let listsBefore = rig.listCalls.count
    let conn = rig.harness.factory.connection(0)
    conn.emit(catalogChanged([PK]))

    try #require(await awaitPublished("notify applied authoritative row", rig.model.$sessions) { _ in
        rig.model.sessionSummary(for: newId)?.title == "authoritative notify title"
    })

    let notifyWindows = Array(rig.windowCalls.dropFirst(windowsBefore))
    let notifyLists = Array(rig.listCalls.dropFirst(listsBefore))
    #expect(notifyWindows.contains { $0.project == PK && $0.rows == 0 && $0.ids.isEmpty })
    #expect(notifyLists.count == 1)
    #expect(notifyLists.allSatisfy { $0.project == PK && $0.rows == nil })
    #expect(notifyLists.map(\.ids) == [[newId, firstRetained, secondRetained]])

    let visibleOrder = try #require(rig.model.sessionOrder[PK])
    let targeted = try #require(notifyLists.first)
    #expect(visibleOrder == expectedVisibleOrder)
    #expect(visibleOrder.first == newId)
    #expect(targeted.ids == [newId, firstRetained, secondRetained])
    #expect(rig.model.sessionSummary(for: newId)?.title == "authoritative notify title")
    print("notify windows=\(notifyWindows.count); targeted lists=\(notifyLists.count); first target=\(targeted.ids.first ?? "none")")
}

@MainActor
@Test func sparseReorderedPrependedPageMatchesIDsAndIgnoresUnrequestedRows() async throws {
    let rig = try SessionWindowRig(count: 62)
    try await rig.connect()
    await rig.enter()

    let originalIds = rig.ids
    let sourceRows = rig.dataset.value
    let absentId = try #require(originalIds.dropFirst(30).first)
    let expectedRequest = Array(originalIds[30..<60])
    let prependedId = try #require(originalIds.dropFirst(61).first)
    var malformedRows = [try #require(sourceRows.first { $0["id"]?.string == prependedId })]
    for id in expectedRequest.dropFirst().reversed() {
        malformedRows.append(try #require(sourceRows.first { $0["id"]?.string == id }))
    }

    rig.dataset.set(sourceRows.filter { $0["id"]?.string != absentId })
    let serveMalformed = UnsafeBox(true)
    let connection = rig.harness.factory.connection(0)
    let preservedRoute = connection.route
    connection.route = { method, params in
        guard method == "session/list" else { return preservedRoute(method, params) }
        let requested = params?["sessionIds"]?.array?.compactMap(\.string) ?? []
        rig.calls.set(rig.calls.value + [SessionDirTrace(method: method,
                                                         project: params?["projectKey"]?.string,
                                                         rows: nil,
                                                         ids: requested)])
        if serveMalformed.value {
            serveMalformed.set(false)
            return .array(malformedRows)
        }
        return .array(requested.compactMap { id in
            rig.dataset.value.first { $0["id"]?.string == id }
        })
    }

    await rig.model.loadMoreSessions(projectKey: PK)
    #expect(rig.listCalls.count == 1)
    let firstCall = try #require(rig.listCalls.first)
    #expect(firstCall.project == PK)
    #expect(firstCall.ids == expectedRequest)
    #expect(rig.model.sessionSummary(for: absentId) == nil)
    #expect(rig.model.sessionOrder[PK]?.contains(absentId) == false)
    #expect(rig.model.sessionSummary(for: prependedId) == nil,
            "unrequested prepended row must not satisfy pagination")

    for id in expectedRequest.dropFirst() {
        let actual = try #require(rig.model.sessionSummary(for: id),
                                  "reordered sparse row missing for \(id)")
        let row = try #require(sourceRows.first { $0["id"]?.string == id })
        let expected = try SessionWindowRig.expectedSummary(row)
        #expect(actual == expected)
    }

    await rig.model.loadMoreSessions(projectKey: PK)
    #expect(rig.listCalls.count == 2)
    #expect(rig.listCalls.last?.ids == [originalIds[60], prependedId])
    #expect(rig.model.sessionSummary(for: prependedId) != nil)
}

@MainActor
@Test func fullyReadRefreshPagesOnlyANewlyAppearingGap() async throws {
    let rig = try SessionWindowRig(count: 121)
    try await rig.connect()
    await rig.enter()

    for _ in 0..<4 {
        await rig.model.loadMoreSessions(projectKey: PK)
    }
    #expect(rig.model.sessionOrder[PK] == rig.ids)
    try rig.expectLoadedRows(upTo: 121)
    let fullyReadPageCount = rig.listCalls.count
    #expect(fullyReadPageCount == 4)

    await rig.model.loadMoreSessions(projectKey: PK)
    #expect(rig.listCalls.count == fullyReadPageCount,
            "fully read directory must not page again")
    await rig.model.refreshCatalog()
    #expect(rig.listCalls.count == fullyReadPageCount,
            "same refresh must not page a fully read directory")

    guard case var .object(headRow) = rig.template else { throw KernelError.invalidResponse }
    guard case var .object(gapRow) = rig.template else { throw KernelError.invalidResponse }
    let headId = "22222222-0000-4000-8000-000000000001"
    let gapId = "22222222-0000-4000-8000-000000000002"
    headRow["id"] = .string(headId)
    headRow["title"] = .string("refresh head")
    headRow["updatedAt"] = .string("2026-12-01T00:00:00.000Z")
    gapRow["id"] = .string(gapId)
    gapRow["title"] = .string("refresh gap")
    gapRow["updatedAt"] = .string("2026-12-01T00:01:00.000Z")

    var reorderedRows = rig.dataset.value
    let movedRow = reorderedRows.remove(at: 45)
    reorderedRows.insert(movedRow, at: 32)
    reorderedRows.insert(.object(gapRow), at: 35)
    reorderedRows.insert(.object(headRow), at: 0)
    rig.dataset.set(reorderedRows)

    await rig.model.refreshCatalog()
    #expect(rig.listCalls.count == fullyReadPageCount,
            "window rows alone must not repage reordered resident rows")
    await rig.model.loadMoreSessions(projectKey: PK)
    #expect(rig.listCalls.count == fullyReadPageCount + 1)
    #expect(rig.listCalls.last?.ids == [gapId],
            "reordered resident rows must not be refetched around the gap")

    let expectedHead = try SessionWindowRig.expectedSummary(.object(headRow))
    let actualHead = try #require(rig.model.sessionSummary(for: headId))
    #expect(actualHead == expectedHead)
    let expectedGap = try SessionWindowRig.expectedSummary(.object(gapRow))
    let actualGap = try #require(rig.model.sessionSummary(for: gapId))
    #expect(actualGap == expectedGap)
    #expect(rig.model.sessionOrder[PK] == reorderedRows.compactMap { $0["id"]?.string })

    await rig.model.refreshCatalog()
    #expect(rig.listCalls.count == fullyReadPageCount + 1)
}

@MainActor
@Test func latePageResponseIsFencedByNewerRefresh() async throws {
    let rig = try SessionWindowRig(count: 31)
    try await rig.connect()
    await rig.enter()

    let originalIds = rig.ids
    let staleId = originalIds[30]
    let connection = rig.harness.factory.connection(0)
    connection.gate("session/list")
    var releasePage = true
    defer {
        if releasePage { connection.ungate("session/list") }
    }

    let cursor = rig.harness.log.cursor()
    let page = Task { await rig.model.loadMoreSessions(projectKey: PK) }
    try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "session/list" && $0.stage == "parked"
    } != nil)

    guard case var .object(headRow) = rig.template else { throw KernelError.invalidResponse }
    let headId = "22222222-0000-4000-8000-000000000003"
    headRow["id"] = .string(headId)
    headRow["title"] = .string("newer refresh head")
    headRow["updatedAt"] = .string("2026-12-01T00:02:00.000Z")
    rig.dataset.set([.object(headRow)] + rig.dataset.value)

    await rig.model.refreshCatalog()
    let expectedOrder = [headId] + originalIds
    #expect(rig.model.sessionOrder[PK] == expectedOrder)

    connection.ungate("session/list")
    releasePage = false
    await page.value

    #expect(rig.listCalls.count == 1)
    #expect(rig.listCalls.first?.ids == [staleId])
    #expect(rig.model.sessionOrder[PK] == expectedOrder)
    #expect(rig.model.sessionSummary(for: staleId) == nil,
            "a page started before the newer refresh must be fenced")
}

@MainActor
@Test func missingMiddleRowIsEvictedWithoutSkippingLaterRows() async throws {
    let rig = try SessionWindowRig(count: 61)
    try await rig.connect()
    await rig.enter()

    let originalIds = rig.ids
    let absentId = originalIds[30]
    let expectedRequest = Array(originalIds[30..<60])
    rig.dataset.set(rig.dataset.value.filter { $0["id"]?.string != absentId })

    await rig.model.loadMoreSessions(projectKey: PK)
    #expect(rig.listCalls.count == 1)
    #expect(rig.listCalls.first?.ids == expectedRequest)
    #expect(rig.model.sessionSummary(for: absentId) == nil)
    var expectedOrder = originalIds
    expectedOrder.removeAll { $0 == absentId }
    #expect(rig.model.sessionOrder[PK] == expectedOrder)

    for id in expectedRequest.dropFirst() {
        let actual = try #require(rig.model.sessionSummary(for: id),
                                  "later row missing after sparse eviction")
        let row = try #require(rig.dataset.value.first { $0["id"]?.string == id })
        let expected = try SessionWindowRig.expectedSummary(row)
        #expect(actual == expected)
    }

    await rig.model.loadMoreSessions(projectKey: PK)
    #expect(rig.listCalls.count == 2)
    #expect(rig.listCalls.last?.ids == [originalIds[60]],
            "eviction must not skip or repeat the following server row")
    #expect(rig.model.sessionSummary(for: originalIds[60]) != nil)
}

@MainActor
@Test func pageFailureThenWindowFailureRetriesReplacementWindow() async throws {
    let rig = try SessionWindowRig(count: 31)
    let failWindow = UnsafeBox(false)
    let failPage = UnsafeBox(false)
    let windowErrorCount = UnsafeBox(0)
    let pageErrorCount = UnsafeBox(0)
    rig.harness.factory.errorRoute = { method, _ in
        if method == "session/window", failWindow.value {
            failWindow.set(false)
            windowErrorCount.set(windowErrorCount.value + 1)
            return rpcError(message: "pull rejected", dataCode: "TEST_WINDOW")
        }
        if method == "session/list", failPage.value {
            failPage.set(false)
            pageErrorCount.set(pageErrorCount.value + 1)
            return rpcError(message: "page rejected", dataCode: "TEST_PAGE")
        }
        return nil
    }

    try await rig.connect()
    await rig.enter()
    failPage.set(true)
    await rig.model.loadMoreSessions(projectKey: PK)
    #expect(pageErrorCount.value == 1)
    #expect(rig.model.projectListErrors[PK] == "会话分页读取失败：page rejected")
    #expect(rig.listCalls.isEmpty)

    failWindow.set(true)
    await rig.model.refreshCatalog()
    #expect(windowErrorCount.value == 1)
    #expect(rig.model.projectListErrors[PK] == "会话列表读取失败：pull rejected")

    await rig.model.retryProjectDirectory(PK)
    #expect(rig.windowCalls.count == 2)
    #expect(rig.listCalls.isEmpty,
            "superseded page failure must not be retried before the replacement window")
    #expect(rig.model.projectListErrors[PK] == nil)
    #expect(rig.model.sessionOrder[PK] == rig.ids)
}

@MainActor
@Test func windowFailureThenPageFailureRetriesLatestPageSlice() async throws {
    let rig = try SessionWindowRig(count: 31)
    let failWindow = UnsafeBox(false)
    let failPage = UnsafeBox(false)
    let windowErrorCount = UnsafeBox(0)
    let pageErrorCount = UnsafeBox(0)
    rig.harness.factory.errorRoute = { method, _ in
        if method == "session/window", failWindow.value {
            failWindow.set(false)
            windowErrorCount.set(windowErrorCount.value + 1)
            return rpcError(message: "pull rejected", dataCode: "TEST_WINDOW")
        }
        if method == "session/list", failPage.value {
            failPage.set(false)
            pageErrorCount.set(pageErrorCount.value + 1)
            return rpcError(message: "page rejected", dataCode: "TEST_PAGE")
        }
        return nil
    }

    try await rig.connect()
    await rig.enter()
    failWindow.set(true)
    await rig.model.refreshCatalog()
    #expect(windowErrorCount.value == 1)
    #expect(rig.model.projectListErrors[PK] == "会话列表读取失败：pull rejected")

    let expectedPage = Array(rig.ids[30..<31])
    failPage.set(true)
    await rig.model.loadMoreSessions(projectKey: PK)
    #expect(pageErrorCount.value == 1)
    #expect(rig.listCalls.isEmpty)
    #expect(rig.model.projectListErrors[PK] == "会话分页读取失败：page rejected")

    await rig.model.retryProjectDirectory(PK)
    #expect(rig.windowCalls.count == 1,
            "latest page failure must not retry the superseded window")
    #expect(rig.listCalls.count == 1)
    #expect(rig.listCalls.last?.ids == expectedPage)
    #expect(rig.model.projectListErrors[PK] == nil)
    #expect(windowErrorCount.value == 1)
    #expect(pageErrorCount.value == 1)
}

@MainActor
@Test func lateCreateReturnsInstalledAuthoritativeSummaryUnchanged() async throws {
    let rig = try SessionWindowRig(count: 0)
    try await rig.connect()
    await rig.enter()

    let createdId = try #require(try fixtureJSON("session-create.json")["sessionId"]?.string)
    guard case var .object(row) = rig.template else { throw KernelError.invalidResponse }
    row["id"] = .string(createdId)
    row["title"] = .string("Authoritative renamed title")
    row["status"] = .string("stopped")
    row["owner"] = .object(["kind": .string("none")])
    row["updatedAt"] = .string("2026-12-01T02:03:04.000Z")
    row["tags"] = .array([.string("authoritative"), .string("all-fields")])

    let connection = rig.harness.factory.connection(0)
    connection.gate("session/create")
    var releaseCreate = true
    var releaseCatalog = false
    defer {
        if releaseCatalog { connection.ungate("project/list") }
        if releaseCreate { connection.ungate("session/create") }
    }

    let cursor = rig.harness.log.cursor()
    let pending = Task { await rig.model.createSession(projectKey: PK, prompt: "original prompt") }
    try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "session/create" && $0.stage == "parked"
    } != nil)

    rig.dataset.set([.object(row)])
    await rig.model.refreshCatalog()
    let authoritative = try #require(rig.model.sessionSummary(for: createdId))
    let expectedAuthoritative = try SessionWindowRig.expectedSummary(.object(row))
    #expect(authoritative == expectedAuthoritative)
    #expect(authoritative.title == "Authoritative renamed title")
    #expect(authoritative.status.rawValue == "stopped")
    #expect(authoritative.updatedAt == expectedAuthoritative.updatedAt)
    #expect(rig.model.sessionOrder[PK]?.first == createdId)

    connection.gate("project/list")
    releaseCatalog = true
    connection.ungate("session/create")
    releaseCreate = false

    let confirmation = try #require(await pending.value)
    #expect(confirmation.sessionId == createdId)
    #expect(confirmation.summary == authoritative)
    #expect(confirmation.summary == expectedAuthoritative)
    let compatibilityRow = try #require(rig.model.sessions[PK]?.first(where: { $0.id == createdId }))
    #expect(compatibilityRow == authoritative)

    let visible = try #require(rig.model.sessionSummary(for: createdId))
    #expect(visible == authoritative)
    #expect(visible == expectedAuthoritative)
    #expect(visible.title == "Authoritative renamed title")
    #expect(visible.status.rawValue == "stopped")
    #expect(visible.updatedAt == authoritative.updatedAt)
    #expect(rig.model.sessionOrder[PK]?.first == createdId)
    #expect(rig.harness.log.count(of: "session/create") == 1)

    print("late create authoritative: id=\(createdId); order first=\(rig.model.sessionOrder[PK]?.first == createdId); title=\(visible.title); status=\(visible.status.rawValue); updatedAt=\(visible.updatedAt); create count=\(rig.harness.log.count(of: "session/create"))")

    connection.ungate("project/list")
    releaseCatalog = false
}
}

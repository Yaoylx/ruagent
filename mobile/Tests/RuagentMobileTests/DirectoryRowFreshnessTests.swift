import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

@MainActor @Suite struct DirectoryRowFreshnessTests {
    private func mutate(_ source: JSONValue, owner: String? = nil, title: String? = nil) throws -> JSONValue {
        guard case var .object(row) = source else { throw KernelError.invalidResponse }
        if let owner { row["owner"] = .object(["kind": .string(owner)]) }
        if let title { row["title"] = .string(title) }
        return .object(row)
    }

    private func syntheticRow(_ template: JSONValue, index: Int) throws -> JSONValue {
        guard case var .object(row) = template else { throw KernelError.invalidResponse }
        row["id"] = .string(String(format: "33333333-0000-4000-8000-%012d", index + 1))
        row["title"] = .string("synthetic prepended row \(index)")
        row["updatedAt"] = .string(String(format: "2026-11-30T01:%02d:%02d.000Z", 59 - index, index % 60))
        row["status"] = .string(index.isMultiple(of: 2) ? "active" : "stopped")
        row["owner"] = .object(["kind": .string(index.isMultiple(of: 2) ? "none" : "thisServer")])
        return .object(row)
    }

    @Test func failedRefreshKeepsCachedRowUntilExplicitRetryInstallsFreshOwner() async throws {
        let rig = try SessionWindowRig(count: 2)
        try await rig.connect()
        let connection = rig.harness.factory.connection(0)
        await rig.enter()

        let id = try #require(rig.ids.dropFirst().first)
        let cached = try #require(rig.dataset.value.dropFirst().first)
        #expect(rig.model.sessionSummary(for: id)?.owner == .thisServer)

        var changed = rig.dataset.value
        changed[1] = try mutate(cached, owner: "none", title: "server truth after failed refresh")
        rig.dataset.set(changed)

        let failures = UnsafeBox<[String]>([])
        connection.errorRoute = { method, params in
            let ids = params?["sessionIds"]?.array?.compactMap(\.string) ?? []
            if method == "session/window" {
                failures.set(failures.value + ["window offline"])
                return rpcError(message: "window offline", dataCode: "WINDOW_ERR")
            }
            if method == "session/list", ids == [id], !failures.value.contains("explicit offline") {
                failures.set(failures.value + ["explicit offline"])
                return rpcError(message: "explicit offline", dataCode: "POINT_ERR")
            }
            return nil
        }

        rig.calls.set([])
        await rig.model.refreshCatalog()
        #expect(failures.value == ["window offline"])
        #expect(String(describing: rig.model.projectListErrors[PK]).contains("window offline"))
        #expect(rig.windowCalls.isEmpty)
        #expect(rig.listCalls.isEmpty)
        #expect(rig.model.sessionSummary(for: id)?.title == cached["title"]?.string)

        let failedSelection = await rig.model.resolveSessionForNavigation(projectKey: PK, sessionId: id)
        #expect(failedSelection == nil)
        #expect(failures.value == ["window offline", "explicit offline"])
        #expect(String(describing: rig.model.projectListErrors[PK]).contains("window offline"))
        #expect(String(describing: rig.model.sessionRowError(projectKey: PK, sessionId: id)).contains("explicit offline"))
        #expect(rig.windowCalls.isEmpty)
        #expect(rig.listCalls.isEmpty)
        #expect(rig.model.sessionSummary(for: id)?.title == cached["title"]?.string)
        #expect(rig.model.sessionSummary(for: id)?.owner == .thisServer)

        await rig.model.loadSession(projectKey: PK, sessionId: id)
        let resolved = try #require(await rig.model.resolveSessionForNavigation(projectKey: PK, sessionId: id))
        #expect(resolved.title == "server truth after failed refresh")
        #expect(resolved.owner == .none)
        #expect(String(describing: rig.model.projectListErrors[PK]).contains("window offline"))
        #expect(rig.model.sessionRowError(projectKey: PK, sessionId: id) == nil)
        #expect(rig.windowCalls.isEmpty)
        #expect(rig.listCalls.map(\.ids) == [[id]])
    }

    @Test func parkedTailSelectionObservesHeadRenameWithoutDuplicatingTailRead() async throws {
        let rig = try SessionWindowRig(count: 31)
        try await rig.connect()
        let connection = rig.harness.factory.connection(0)
        await rig.enter()
        await rig.model.loadMoreSessions(projectKey: PK)
        await rig.model.refreshCatalog()

        let tail = try #require(rig.ids.last)
        let tailRow = try #require(rig.dataset.value.last)
        let head = try #require(rig.ids.first)
        let originalTailTitle = try #require(tailRow["title"]?.string)
        rig.calls.set([])

        connection.gate("session/list")
        var gateReleased = false
        defer {
            if !gateReleased { connection.ungate("session/list") }
        }

        let marker = rig.harness.log.cursor()
        let parkedSelection = Task {
            await rig.model.resolveSessionForNavigation(projectKey: PK, sessionId: tail)
        }
        try #require(await rig.harness.log.nextBounded(after: marker, timeout: 2) {
            $0.method == "session/list" && $0.stage == "parked"
        } != nil)

        var renamed = rig.dataset.value
        renamed[0] = try mutate(renamed[0], title: "renamed head while tail read is parked")
        rig.dataset.set(renamed)
        await rig.model.refreshCatalog()
        try #require(await awaitPublished("renamed head", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
            $0[head]?.title == "renamed head while tail read is parked"
        })
        #expect(rig.model.sessionOrder[PK]?.first == head)
        #expect(rig.model.sessionOrder[PK]?.last == tail)
        #expect(rig.model.sessionSummary(for: tail)?.title == originalTailTitle)

        connection.ungate("session/list")
        gateReleased = true
        let resolved = try #require(await parkedSelection.value)
        #expect(resolved.title == originalTailTitle)
        #expect(resolved.owner == .none)
        #expect(rig.windowCalls.count > 0)
        #expect(rig.listCalls.map(\.ids) == [[tail]])
    }

    @Test func staleVisibleRowsRevalidateOnlyTheirIDsOnceAndNavigationUsesFreshOwner() async throws {
        let rig = try SessionWindowRig(count: 2)
        try await rig.connect()
        await rig.enter()

        let first = try #require(rig.ids.first)
        let second = try #require(rig.ids.dropFirst().first)
        let originalFirst = try #require(rig.dataset.value.first)
        let originalSecond = try #require(rig.dataset.value.dropFirst().first)

        var replacement: [JSONValue] = []
        for index in 0..<30 {
            replacement.append(try syntheticRow(rig.template, index: index))
        }
        replacement.append(try mutate(originalFirst, owner: "heldByOther", title: "new A"))
        replacement.append(try mutate(originalSecond, owner: "none", title: "new B"))
        rig.dataset.set(replacement)

        rig.calls.set([])
        await rig.model.refreshCatalog()
        #expect(rig.listCalls.isEmpty)

        // The viewport report is synchronous, while its RPC and projection are asynchronous.
        rig.model.setVisibleSessionRows(projectKey: PK, ids: [first, second])
        try #require(await awaitPublished("visible row revalidation", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
            $0[first]?.title == "new A" && $0[second]?.title == "new B"
        })

        #expect(rig.listCalls.count == 1)
        let revalidation = try #require(rig.listCalls.first)
        #expect(Set(revalidation.ids) == [first, second])
        #expect(rig.listCalls.filter { $0.ids.contains(first) }.count == 1)
        #expect(rig.listCalls.filter { $0.ids.contains(second) }.count == 1)
        #expect(rig.model.sessionSummary(for: first)?.owner == .heldByOther)
        #expect(rig.model.sessionSummary(for: first)?.title == "new A")
        #expect(rig.model.sessionSummary(for: second)?.title == "new B")

        let resolved = try #require(await rig.model.resolveSessionForNavigation(projectKey: PK, sessionId: first))
        #expect(resolved.owner == .heldByOther)
        #expect(resolved.title == "new A")
        #expect(rig.listCalls.count == 1)
    }

    @Test func farPlaceholderAndNormalBottomRequestsRemainDistinct() async throws {
        let rig = try SessionWindowRig(count: 61)
        try await rig.connect()
        await rig.enter()
        let far = try #require(rig.ids.last)

        rig.calls.set([])
        await rig.model.loadSession(projectKey: PK, sessionId: far)
        try #require(await awaitPublished("far placeholder body", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
            $0[far] != nil
        })
        #expect(rig.listCalls.count == 1)
        let farCall = try #require(rig.listCalls.first)
        #expect(farCall.ids == [far])
        #expect(rig.model.sessionSummary(for: far) != nil)

        rig.calls.set([])
        await rig.model.loadMoreSessions(projectKey: PK)
        #expect(rig.listCalls.count == 1)
        let bottomCall = try #require(rig.listCalls.first)
        #expect(bottomCall.ids == Array(rig.ids[30..<60]))
        #expect(!bottomCall.ids.contains(far))
        #expect(rig.model.sessionOrder[PK]?.count == 61)
    }

    @Test func rowErrorPreservesCachedRowAndRetryDoesNotReadUnrelatedRowsOrUseStaleAuthority() async throws {
        let rig = try SessionWindowRig(count: 2)
        try await rig.connect()
        await rig.enter()

        let target = try #require(rig.ids.first)
        let unrelated = try #require(rig.ids.dropFirst().first)
        let originalTarget = try #require(rig.dataset.value.first)
        let originalUnrelated = try #require(rig.dataset.value.dropFirst().first)
        let originalTitle = try #require(rig.model.sessionSummary(for: target)?.title)
        let originalOwner = try #require(rig.model.sessionSummary(for: target)?.owner)
        let originalUnrelatedTitle = try #require(rig.model.sessionSummary(for: unrelated)?.title)
        let originalUnrelatedOwner = try #require(rig.model.sessionSummary(for: unrelated)?.owner)
        #expect(originalTitle == "directory row 0")

        // A newer window advertises changed row state outside the visible prefix,
        // leaving the cached target row old until it is explicitly retried.
        let refreshedPrefix = try (0..<30).map { index in
            try syntheticRow(originalTarget, index: index)
        }
        rig.dataset.set(refreshedPrefix + [
            try mutate(originalTarget, owner: "heldByOther", title: "server truth"),
            originalUnrelated
        ])
        await rig.model.setProjectVisible(PK, false)
        await rig.enter()

        let connection = rig.harness.factory.connection(0)
        let failing = UnsafeBox(true)
        let failedAttempts = UnsafeBox(0)
        let wantedIDs = [target]
        connection.errorRoute = { method, params in
            if failing.value,
               method == "session/list",
               params?["sessionIds"]?.array?.compactMap(\.string) == wantedIDs {
                failedAttempts.set(failedAttempts.value + 1)
                return rpcError(message: "row backend failed", dataCode: "ROW_READ_FAILED")
            }
            return nil
        }

        rig.calls.set([])
        await rig.model.loadSession(projectKey: PK, sessionId: target)
        #expect(rig.model.sessionRowError(projectKey: PK, sessionId: target)?.contains("row backend failed") == true)
        #expect(failedAttempts.value == 1)
        #expect(rig.listCalls.count == 0)
        #expect(rig.model.sessionSummary(for: target)?.title == originalTitle)
        #expect(rig.model.sessionSummary(for: target)?.owner == originalOwner)
        #expect(rig.model.sessionSummary(for: unrelated)?.title == originalUnrelatedTitle)
        #expect(rig.model.sessionSummary(for: unrelated)?.owner == originalUnrelatedOwner)

        rig.calls.set([])
        failing.set(false)
        await rig.model.loadSession(projectKey: PK, sessionId: target)
        #expect(rig.model.sessionRowError(projectKey: PK, sessionId: target) == nil)
        #expect(failedAttempts.value == 1)
        #expect(rig.model.sessionSummary(for: target)?.title == "server truth")
        #expect(rig.model.sessionSummary(for: target)?.owner == .heldByOther)
        #expect(rig.model.sessionSummary(for: unrelated)?.title == originalUnrelatedTitle)
        #expect(rig.model.sessionSummary(for: unrelated)?.owner == originalUnrelatedOwner)
        #expect(rig.listCalls.count == 1)
        let retry = try #require(rig.listCalls.first)
        #expect(retry.ids == wantedIDs)
        #expect(!retry.ids.contains(unrelated))
    }

    @Test func lateReadAfterExitAndReentryCannotInstallOldFields() async throws {
        let rig = try SessionWindowRig(count: 1)
        try await rig.connect()
        await rig.enter()
        let id = try #require(rig.ids.first)
        let original = try #require(rig.dataset.value.first)
        let oldOwner = try #require(rig.model.sessionSummary(for: id)?.owner)
        let oldTitle = try #require(rig.model.sessionSummary(for: id)?.title)

        var newWindow: [JSONValue] = []
        for index in 0..<30 {
            newWindow.append(try syntheticRow(rig.template, index: index))
        }
        newWindow.append(original)
        rig.dataset.set(newWindow)
        await rig.model.setProjectVisible(PK, false)
        await rig.enter()

        let cachedBeforeGate = try #require(rig.model.sessionSummary(for: id))
        #expect(cachedBeforeGate.owner == oldOwner)
        #expect(cachedBeforeGate.title == oldTitle)
        #expect(rig.model.sessionOrder[PK]?.count == 31)
        #expect(rig.model.sessionOrder[PK]?[30] == id)

        let connection = rig.harness.factory.connection(0)
        connection.gate("session/list")
        var gateReleased = false
        defer {
            if !gateReleased { connection.ungate("session/list") }
        }

        let marker = rig.harness.log.cursor()
        let staleSelection = Task {
            await rig.model.resolveSessionForNavigation(projectKey: PK, sessionId: id)
        }
        try #require(await rig.harness.log.nextBounded(after: marker, timeout: 2) {
            $0.method == "session/list" && $0.stage == "parked"
        } != nil)

        await rig.model.setProjectVisible(PK, false)
        let currentTruth = try mutate(original, owner: "heldByOther", title: "current truth")
        rig.dataset.set([currentTruth])
        await rig.enter()
        try #require(await awaitPublished("newer window row", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
            $0[id]?.owner == .heldByOther && $0[id]?.title == "current truth"
        })

        // The parked old read must not be able to install this even-later, incorrect body.
        newWindow[30] = try mutate(original, owner: "none", title: "late wrong body")
        rig.dataset.set(newWindow)
        connection.ungate("session/list")
        gateReleased = true
        let staleResult = await staleSelection.value

        #expect(staleResult == nil)
        let cached = try #require(rig.model.sessionSummary(for: id))
        #expect(cached.owner == .heldByOther)
        #expect(cached.title == "current truth")
        #expect(cached.owner != oldOwner || cached.title != oldTitle)
    }

    @Test func partialFailedPageRetryReadsOnlyRowsStillMissingBodies() async throws {
        let rig = try SessionWindowRig(count: 64)
        try await rig.connect()
        await rig.enter()

        let failedPageIDs = Array(rig.ids[30..<60])
        let pointSatisfiedID = try #require(failedPageIDs.first)
        let remainingIDs = Array(failedPageIDs.dropFirst())
        let row61ID = rig.ids[60]
        let rows61Through64 = Array(rig.ids[60..<64])
        let failPage = UnsafeBox(true)
        let failures = UnsafeBox(0)
        rig.harness.factory.connection(0).errorRoute = { method, params in
            if failPage.value,
               method == "session/list",
               params?["sessionIds"]?.array?.compactMap { $0.string } == failedPageIDs {
                failures.set(failures.value + 1)
                return rpcError(message: "partial page backend failed", dataCode: "PAGE_READ_FAILED")
            }
            return nil
        }

        rig.calls.set([])
        await rig.model.loadMoreSessions(projectKey: PK)
        #expect(failures.value == 1)
        #expect(rig.model.projectListErrors[PK]?.contains("partial page backend failed") == true)
        #expect(failedPageIDs.allSatisfy { rig.model.sessionSummary(for: $0) == nil })
        #expect(rows61Through64.allSatisfy { rig.model.sessionSummary(for: $0) == nil })

        failPage.set(false)
        await rig.model.loadSession(projectKey: PK, sessionId: pointSatisfiedID)
        let satisfiedExpected = try SessionWindowRig.expectedSummary(rig.dataset.value[30])
        #expect(rig.model.sessionSummary(for: pointSatisfiedID) == satisfiedExpected)
        #expect(remainingIDs.allSatisfy { rig.model.sessionSummary(for: $0) == nil })
        #expect(rig.model.sessionSummary(for: row61ID) == nil)

        rig.calls.set([])
        await rig.model.retryProjectDirectory(PK)
        #expect(rig.model.projectListErrors[PK] == nil)
        #expect(rig.listCalls.map { $0.ids } == [remainingIDs])
        #expect(rig.listCalls.count == 1)
        #expect(!remainingIDs.contains(row61ID))
        #expect(rows61Through64.allSatisfy { !remainingIDs.contains($0) })

        for index in 30..<60 {
            let expected = try SessionWindowRig.expectedSummary(rig.dataset.value[index])
            #expect(rig.model.sessionSummary(for: rig.ids[index]) == expected)
        }
        #expect(rig.model.sessionSummary(for: row61ID) == nil)
    }

    @Test func warmNavigationDuringGatedReentryUsesActualNoneOwnerWithoutExtraReads() async throws {
        let rig = try SessionWindowRig(count: 1)
        rig.dataset.set([try mutate(try #require(rig.dataset.value.first), owner: "thisServer", title: "warm old owner")])
        try await rig.connect()
        await rig.enter()
        let rowIDs = rig.ids
        let rowID = try #require(rowIDs.first)
        #expect(rig.model.sessionSummary(for: rowID)?.owner == Wire.SessionOwner.thisServer)

        rig.dataset.set([try mutate(try #require(rig.dataset.value.first), owner: "none", title: "actual none owner")])
        await rig.model.setProjectVisible(PK, false)

        let connection = rig.harness.factory.connection(0)
        connection.gate("session/window")
        var gateReleased = false
        defer {
            if !gateReleased { connection.ungate("session/window") }
        }
        let marker = rig.harness.log.cursor()
        let reentry = Task {
            await rig.model.setProjectVisible(PK, true)
            await rig.model.openProject(PK)
            await rig.model.loadProjectConfig(PK)
        }
        try #require(await rig.harness.log.nextBounded(after: marker, timeout: 2) {
            $0.method == "session/window" && $0.stage == "parked"
        } != nil)

        rig.calls.set([])
        let navigation = Task {
            await rig.model.resolveSessionForNavigation(projectKey: PK, sessionId: rowID)
        }
        await Task.yield()
        connection.ungate("session/window")
        gateReleased = true
        await reentry.value
        try #require(await awaitPublished("actual none owner", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
            $0[rowID]?.owner == Wire.SessionOwner.none && $0[rowID]?.title == "actual none owner"
        })

        let resolved = try #require(await navigation.value)
        #expect(resolved.owner == Wire.SessionOwner.none)
        #expect(resolved.title == "actual none owner")
        #expect(rig.windowCalls.count == 1)
        #expect(rig.listCalls.isEmpty)
        #expect(rig.model.sessionOrder[PK] == rowIDs)
    }
}

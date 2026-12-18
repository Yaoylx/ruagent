import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

@Suite struct DirectoryRetryTests {
    @MainActor
    @Test func acceptedCreateTargetedReadFailureRecoversWithoutCreateOrWindow() async throws {
        let rig = try SessionWindowRig(count: 2)
        try await rig.connect()
        await rig.enter()
        let conn = rig.harness.factory.connection(0)
        let createdId = SID
        let prompt = "recover accepted create"
        let methods = UnsafeBox<[String]>([])
        let createProjects = UnsafeBox<[String]>([])
        let listProjects = UnsafeBox<[String]>([])
        let listIds = UnsafeBox<[[String]]>([])
        let failReads = UnsafeBox(true)
        conn.errorRoute = { method, params in
            if method == "session/create" || method == "session/list" || method == "session/window" {
                methods.set(methods.value + [method])
            }
            let ids = params?["sessionIds"]?.array?.compactMap(\.string) ?? []
            if method == "session/create" {
                createProjects.set(createProjects.value + [params?["projectKey"]?.string ?? "<missing>"])
            }
            if method == "session/list" {
                listProjects.set(listProjects.value + [params?["projectKey"]?.string ?? "<missing>"])
                listIds.set(listIds.value + [ids])
            }
            if method == "session/list", ids == [createdId], failReads.value {
                return .rpc(code: -32000, message: "targeted read failed", data: nil)
            }
            return nil
        }
        rig.calls.set([])

        #expect(await rig.model.createSession(projectKey: PK, prompt: prompt) == nil)
        #expect(methods.value == ["session/create", "session/list"],
                "initial ordered requests: \(methods.value)")
        #expect(createProjects.value == [PK], "create scopes: \(createProjects.value)")
        #expect(listProjects.value == [PK], "read scopes: \(listProjects.value)")
        #expect(listIds.value == [[createdId]], "targeted read ids: \(listIds.value)")

        let recovery = try #require(rig.model.createRecoveries.values.first,
                                    "missing recovery; methods=\(methods.value)")
        #expect(rig.model.createRecoveries.count == 1,
                "recovery count \(rig.model.createRecoveries.count)")
        #expect(!recovery.opId.isEmpty, "create op id must be a nonempty string")
        #expect(recovery.projectKey == PK)
        #expect(recovery.prompt == prompt)
        #expect(recovery.sessionId == createdId)
        #expect(recovery.serverError == nil, "unexpected server error \(String(describing: recovery.serverError))")
        #expect(recovery.readError?.contains("targeted read failed") == true,
                "read error \(String(describing: recovery.readError))")
        #expect(!recovery.rowAvailable)
        #expect(!recovery.gone)

        let samePromptRetry = await rig.model.createSession(projectKey: PK, prompt: prompt)
        #expect(samePromptRetry == nil)
        #expect(methods.value == ["session/create", "session/list"],
                "same-prompt attempt must not resubmit create; methods=\(methods.value)")

        guard case .object(var rowObject) = rig.dataset.value[0] else {
            Issue.record("missing row template object")
            return
        }
        rowObject["id"] = .string(createdId)
        rowObject["title"] = .string("authoritative recovered title")
        rowObject["owner"] = .object(["kind": .string("thisServer")])
        let authoritativeRow = JSONValue.object(rowObject)
        rig.dataset.set([authoritativeRow])
        failReads.set(false)

        let confirmation = await rig.model.retryCreatedSessionRead(recovery)
        let recovered = try #require(confirmation, "targeted retry did not recover; methods=\(methods.value)")
        #expect(recovered.sessionId == createdId)
        let expectedSummary = try SessionWindowRig.expectedSummary(authoritativeRow)
        #expect(recovered.summary == expectedSummary,
                "recovered summary \(recovered.summary)")
        #expect(rig.model.createRecoveries.isEmpty,
                "recoveries remain \(rig.model.createRecoveries)")
        #expect(methods.value == ["session/create", "session/list", "session/list"],
                "final ordered requests: \(methods.value)")
        #expect(listProjects.value == [PK, PK], "read scopes: \(listProjects.value)")
        #expect(listIds.value == [[createdId], [createdId]],
                "every recovery read must target exactly [C]; got \(listIds.value)")
        #expect(rig.listCalls.map(\.ids) == [[createdId]],
                "successful routed list calls \(rig.listCalls)")
        #expect(rig.windowCalls.isEmpty,
                "recovery must not fetch a full window: \(rig.windowCalls)")
    }

    @MainActor
    @Test func partialCreateKeepsBothErrorsAndEmptyRetryMarksGone() async throws {
        let rig = try SessionWindowRig(count: 2)
        try await rig.connect()
        await rig.enter()
        let conn = rig.harness.factory.connection(0)
        let createdId = "f0fd3957-215f-4af8-a6a4-98fd52df11c2"
        let prompt = "partial create keeps draft"
        rig.model.saveCreateDraft(projectKey: PK, text: prompt)
        let methods = UnsafeBox<[String]>([])
        let createProjects = UnsafeBox<[String]>([])
        let listProjects = UnsafeBox<[String]>([])
        let listIds = UnsafeBox<[[String]]>([])
        let failReads = UnsafeBox(true)
        let errorJSON = """
        {"code":"INTERNAL","sessionId":"\(createdId)","turnAdmitted":false}
        """
        let errorData = try JSONDecoder().decode(Wire.RpcErrorData.self,
                                                 from: Data(errorJSON.utf8))
        conn.errorRoute = { method, params in
            if method == "session/create" || method == "session/list" || method == "session/window" {
                methods.set(methods.value + [method])
            }
            let ids = params?["sessionIds"]?.array?.compactMap(\.string) ?? []
            if method == "session/create" {
                createProjects.set(createProjects.value + [params?["projectKey"]?.string ?? "<missing>"])
                return .rpc(code: -32000, message: "attach failed", data: errorData)
            }
            if method == "session/list" {
                listProjects.set(listProjects.value + [params?["projectKey"]?.string ?? "<missing>"])
                listIds.set(listIds.value + [ids])
                if ids == [createdId], failReads.value {
                    return .rpc(code: -32000, message: "summary read failed", data: nil)
                }
            }
            return nil
        }
        rig.calls.set([])

        #expect(await rig.model.createSession(projectKey: PK, prompt: prompt) == nil)
        #expect(methods.value == ["session/create", "session/list"],
                "initial ordered requests: \(methods.value)")
        #expect(createProjects.value == [PK], "create scopes: \(createProjects.value)")
        #expect(listProjects.value == [PK], "read scopes: \(listProjects.value)")
        #expect(listIds.value == [[createdId]], "targeted read ids: \(listIds.value)")

        let recovery = try #require(rig.model.createRecoveries.values.first,
                                    "missing partial-create recovery; methods=\(methods.value)")
        #expect(!recovery.opId.isEmpty, "create op id must be a nonempty string")
        #expect(recovery.prompt == prompt)
        #expect(recovery.sessionId == createdId)
        #expect(recovery.serverError?.contains("attach failed") == true,
                "original server error \(String(describing: recovery.serverError))")
        #expect(recovery.readError?.contains("summary read failed") == true,
                "separate read error \(String(describing: recovery.readError))")
        #expect(recovery.serverError != recovery.readError,
                "server and summary-read errors were merged")
        #expect(!recovery.rowAvailable)
        #expect(!recovery.gone)

        let draftAfterCreate = try #require(rig.model.createDraft(for: PK),
                                            "compose draft lost after partial create")
        #expect(draftAfterCreate.text == prompt,
                "compose text \(String(reflecting: draftAfterCreate.text))")
        #expect(!draftAfterCreate.pending.contains {
            $0.kind == .sessionCreate && $0.text == prompt
        }, "settled partial create remained pending/unknown: \(draftAfterCreate.pending)")

        failReads.set(false)
        let retryConfirmation = await rig.model.retryCreatedSessionRead(recovery)
        #expect(retryConfirmation == nil,
                "empty retry must not produce navigation confirmation")
        let goneRecovery = try #require(rig.model.createRecoveries[recovery.opId],
                                        "gone retry removed rather than marked the recovery")
        #expect(goneRecovery.gone, "recovery not marked gone: \(goneRecovery)")
        #expect(goneRecovery.readError == nil,
                "stale read error \(String(describing: goneRecovery.readError))")
        #expect(goneRecovery.serverError?.contains("attach failed") == true,
                "original server error lost \(String(describing: goneRecovery.serverError))")

        let createListMethods = methods.value.filter {
            $0 == "session/create" || $0 == "session/list"
        }
        #expect(createListMethods == ["session/create", "session/list", "session/list"],
                "ordered create/read requests: \(methods.value)")
        #expect(methods.value.filter { $0 == "session/create" }.count == 1,
                "explicit retry resubmitted create: \(methods.value)")
        #expect(createProjects.value == [PK], "create scopes: \(createProjects.value)")
        #expect(listProjects.value == [PK, PK], "read scopes: \(listProjects.value)")
        #expect(listIds.value == [[createdId], [createdId]],
                "empty retry must reread exactly [C]; got \(listIds.value)")
        #expect(rig.windowCalls.isEmpty,
                "partial-create recovery must not fetch a full window: \(rig.windowCalls)")

        let draftAfterRetry = try #require(rig.model.createDraft(for: PK),
                                           "compose draft lost after empty retry")
        #expect(draftAfterRetry.text == prompt,
                "compose text after retry \(String(reflecting: draftAfterRetry.text))")
        #expect(!draftAfterRetry.pending.contains {
            $0.kind == .sessionCreate && $0.text == prompt
        }, "gone create resurfaced as unknown/pending: \(draftAfterRetry.pending)")
    }
    @MainActor
    @Test func sameIdentityReplacementReleasesPageRetry() async throws {
        let rig = try SessionWindowRig(count: 31)
        try await rig.connect()
        await rig.enter()
        let old = rig.harness.factory.connection(0)
        old.gate("session/list")
        defer { old.ungate("session/list") }
        let marker = rig.harness.log.cursor()
        let pending = Task { await rig.model.loadMoreSessions(projectKey: PK) }
        try #require(await rig.harness.log.nextBounded(after: marker, timeout: 2) {
            $0.method == "session/list" && $0.stage == "parked"
        } != nil)
        old.silentlyKill()
        rig.model.sceneBecameActive()
        try #require(await rig.harness.log.nextBounded(after: marker, timeout: 3) {
            $0.connectionOrdinal != old.ordinal
                && $0.method == "session/window"
                && $0.stage == "replied"
        } != nil)
        old.ungate("session/list")
        await pending.value
        await rig.model.refreshCatalog()
        let replacement = rig.harness.factory.connection(1)
        try #require(rig.model.grantVerified.contains(PK))
        await rig.model.loadMoreSessions(projectKey: PK)
        await rig.model.loadMoreSessions(projectKey: PK)
        let pages = replacement.sentMethods().filter { $0 == "session/list" }.count
        let finalId = try #require(rig.ids.last)
        print("same-identity replacement: page requests=\(pages), final row present=\(rig.model.sessionSummary(for: finalId) != nil)")
        #expect(pages == 1)
        #expect(rig.model.sessionSummary(for: finalId) != nil)
    }

    @MainActor
    @Test func windowRetryKeepsErrorVisibleAndConfigGeneration() async throws {
        let rig = try SessionWindowRig(count: 1)
        let reject = UnsafeBox(true)
        rig.harness.factory.errorRoute = { method, _ in
            if method == "session/window", reject.value {
                reject.set(false)
                return rpcError(message: "read rejected", dataCode: "TEST_WINDOW")
            }
            return nil
        }
        try await rig.connect()
        let connection = rig.harness.factory.connection(0)
        connection.gate("project/config")
        defer { connection.ungate("project/config") }
        let entryCursor = rig.harness.log.cursor()
        let entry = Task { await rig.enter() }
        try #require(await rig.harness.log.nextBounded(after: entryCursor, timeout: 2) {
            $0.method == "project/config" && $0.stage == "parked"
        } != nil)
        try #require(rig.model.projectListErrors[PK] == "会话列表读取失败：read rejected")
        connection.gate("session/window")
        defer { connection.ungate("session/window") }
        let retryCursor = rig.harness.log.cursor()
        let retry = Task { await rig.model.retryProjectDirectory(PK) }
        try #require(await rig.harness.log.nextBounded(after: retryCursor, timeout: 2) {
            $0.method == "session/window" && $0.stage == "parked"
        } != nil)
        #expect(rig.model.projectListErrors[PK] == "会话列表读取失败：read rejected")
        connection.ungate("session/window")
        connection.ungate("project/config")
        await retry.value
        await entry.value
        try #require(await rig.harness.log.nextBounded(after: entryCursor, timeout: 2) {
            $0.method == "project/config" && $0.stage == "replied"
        } != nil)
        await rig.model.refreshCatalog()
        try #require(await awaitPublished("picker", rig.model.$projectModels, deadlineNs: 1_000_000_000) {
            $0[PK] != nil
        })
        let configReads = rig.harness.log.count(of: "project/config")
        print("window retry: config reads=\(configReads), error=\(String(describing: rig.model.projectListErrors[PK]))")
        #expect(configReads == 1)
        #expect(rig.model.projectListErrors[PK] == nil)
        #expect(rig.model.sessionOrder[PK] == rig.ids)
    }

    @MainActor
    @Test func windowAndPageRetriesCoalesceInFlightDuplicates() async throws {
        let rig = try SessionWindowRig(count: 31)
        try await rig.connect()
        await rig.enter()
        let connection = rig.harness.factory.connection(0)
        let rejectWindow = UnsafeBox(true)
        connection.errorRoute = { method, _ in
            if method == "session/window", rejectWindow.value {
                rejectWindow.set(false)
                return rpcError(message: "read rejected", dataCode: "TEST_WINDOW")
            }
            return nil
        }
        await rig.model.refreshCatalog()
        try #require(rig.model.projectListErrors[PK] == "会话列表读取失败：read rejected")
        let windowsBefore = rig.harness.log.count(of: "session/window")
        connection.gate("session/window")
        defer { connection.ungate("session/window") }
        let windowCursor = rig.harness.log.cursor()
        let firstWindowRetry = Task { await rig.model.retryProjectDirectory(PK) }
        try #require(await rig.harness.log.nextBounded(after: windowCursor, timeout: 2) {
            $0.method == "session/window" && $0.stage == "parked"
        } != nil)
        #expect(rig.model.projectListErrors[PK] != nil)
        connection.ungateFutureOnly("session/window")
        let secondWindowRetry = Task { await rig.model.retryProjectDirectory(PK) }
        let windowOverlap = await rig.harness.log.awaitCount(
            of: "session/window", reaching: windowsBefore + 2, timeout: 0.5)
        connection.ungate("session/window")
        await firstWindowRetry.value
        await secondWindowRetry.value
        #expect(!windowOverlap)
        #expect(rig.harness.log.count(of: "session/window") == windowsBefore + 1)

        let rejectPage = UnsafeBox(true)
        connection.errorRoute = { method, _ in
            if method == "session/list", rejectPage.value {
                rejectPage.set(false)
                return rpcError(message: "page rejected", dataCode: "TEST_PAGE")
            }
            return nil
        }
        await rig.model.loadMoreSessions(projectKey: PK)
        try #require(rig.model.projectListErrors[PK] == "会话分页读取失败：page rejected")
        let pagesBefore = rig.harness.log.count(of: "session/list")
        connection.gate("session/list")
        defer { connection.ungate("session/list") }
        let pageCursor = rig.harness.log.cursor()
        let firstPageRetry = Task { await rig.model.retrySessionDirectoryPage(projectKey: PK) }
        try #require(await rig.harness.log.nextBounded(after: pageCursor, timeout: 2) {
            $0.method == "session/list" && $0.stage == "parked"
        } != nil)
        #expect(rig.model.projectListErrors[PK] == "会话分页读取失败：page rejected")
        connection.ungateFutureOnly("session/list")
        let secondPageRetry = Task { await rig.model.retrySessionDirectoryPage(projectKey: PK) }
        let pageOverlap = await rig.harness.log.awaitCount(
            of: "session/list", reaching: pagesBefore + 2, timeout: 0.5)
        connection.ungate("session/list")
        await firstPageRetry.value
        await secondPageRetry.value
        print("retry coalescing: window overlap=\(windowOverlap), page overlap=\(pageOverlap)")
        #expect(!pageOverlap)
        #expect(rig.harness.log.count(of: "session/list") == pagesBefore + 1)
    }
}

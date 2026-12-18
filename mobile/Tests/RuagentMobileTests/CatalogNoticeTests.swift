import Combine
import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

@MainActor private final class TapCompletion: ObservableObject {
    @Published var finished = false
}

@Suite struct CatalogNoticeTests {
    func noticeRow(_ title: String, owner: String = "thisServer", id: String = SID,
                   status: String = "active") throws -> JSONValue {
        guard case var .object(object) = try fixtureJSON("session-list.json").array?.first else {
            throw KernelError.invalidResponse
        }
        object["id"] = .string(id)
        object["title"] = .string(title)
        object["owner"] = .object(["kind": .string(owner)])
        object["status"] = .string(status)
        return .object(object)
    }

    func hostedCatalogNotice(_ rig: SessionWindowRig,
                             sourceLocation: SourceLocation = #_sourceLocation) throws -> KernelClient.Notification {
        let hostedRows: [[String: Any]] = rig.dataset.value.compactMap { row in
            guard row["owner"]?["kind"]?.string == "thisServer",
                  let id = row["id"]?.string else { return nil }
            return [
                "projectKey": PK,
                "sessionId": id,
                "running": row["status"]?.string == "active",
            ]
        }
        let notice = catalogChanged([PK], hostedRows: hostedRows)
        guard case .catalogChanged(let payload) = notice else {
            throw KernelError.invalidResponse
        }
        let expectedIds = rig.dataset.value.compactMap { row in
            row["owner"]?["kind"]?.string == "thisServer" ? row["id"]?.string : nil
        }
        #expect(payload.projectKeys == [PK], sourceLocation: sourceLocation)
        #expect(!payload.sessions.isEmpty, sourceLocation: sourceLocation)
        #expect(Set(payload.sessions.map(\.sessionId)) == Set(expectedIds), sourceLocation: sourceLocation)
        #expect(payload.sessions.allSatisfy { session in
            session.projectKey == PK && rig.dataset.value.contains { row in
                row["id"]?.string == session.sessionId
                    && row["owner"]?["kind"]?.string == "thisServer"
                    && (row["status"]?.string == "active") == session.running
            }
        }, sourceLocation: sourceLocation)
        return notice
    }

    @MainActor @Test func hiddenSessionFailureRequiresExplicitRetry() async throws {
        let harness = makeHarness()
        let model = harness.model
        let sid = SID
        let retryTitle = "manual hidden retry title"
        let originalErrorRoute = harness.factory.errorRoute
        let originalRoute = harness.factory.route
        var fail = true
        var errorParams: [JSONValue?] = []
        var successParams: [JSONValue?] = []
        harness.factory.errorRoute = { method, params in
            let ids = params?["sessionIds"]?.array?.compactMap(\.string) ?? []
            guard fail, method == "session/list", ids == [sid] else {
                return originalErrorRoute?(method, params)
            }
            errorParams.append(params)
            return .rpc(code: -32000, message: "denied-sid", data: nil)
        }
        harness.factory.route = { method, params in
            let ids = params?["sessionIds"]?.array?.compactMap(\.string) ?? []
            guard !fail, method == "session/list", ids == [sid] else {
                return originalRoute(method, params)
            }
            successParams.append(params)
            return .array([
                .object([
                    "id": .string(sid),
                    "model": .string("local/first (unspecified)"),
                    "owner": .object(["kind": .string("thisServer")]),
                    "status": .string("active"),
                    "tags": .array([]),
                    "title": .string(retryTitle),
                    "updatedAt": .string("2026-11-26T11:03:21.931Z"),
                ]),
            ])
        }

        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        try #require(await awaitPublished("verified", model.$grantVerified) { $0.contains(PK) })
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        await model.openProject(PK)
        let session = try #require(model.sessionSummary(for: sid))
        await model.view(session: session, projectKey: PK)
        await model.setProjectVisible(PK, false)

        let windowsBefore = harness.log.count(of: "session/window")
        harness.factory.connection(0).emit(catalogChanged([PK]))
        try #require(await awaitPublished("hidden error", model.$hiddenSessionErrors) { $0[sid] != nil })
        #expect(model.hiddenSessionErrors[sid]?.contains("denied-sid") == true)
        #expect(errorParams.count == 1)
        #expect(errorParams.first??["projectKey"]?.string == PK)
        #expect(errorParams.first??["sessionIds"]?.array?.compactMap(\.string) == [sid])
        #expect(successParams.isEmpty)
        #expect(model.sessionSummary(for: sid)?.title == "fixture first prompt")

        let secondNoticeCursor = harness.log.cursor()
        harness.factory.connection(0).emit(catalogChanged([PK]))
        _ = try #require(await harness.log.nextBounded(after: secondNoticeCursor, timeout: 2) {
            $0.method == "kernel/status" && $0.stage == "replied"
        })
        await model.refreshCatalog()
        #expect(errorParams.count == 1)
        #expect(successParams.isEmpty)
        #expect(harness.log.count(of: "session/window") == windowsBefore)
        #expect(model.sessionSummary(for: sid)?.title == "fixture first prompt")

        fail = false
        await model.retryHiddenSessionSummary(sessionId: sid)
        try #require(await awaitPublished("hidden error cleared", model.$hiddenSessionErrors) { $0[sid] == nil })
        #expect(errorParams.count == 1)
        #expect(successParams.count == 1)
        #expect(successParams.first??["projectKey"]?.string == PK)
        #expect(successParams.first??["sessionIds"]?.array?.compactMap(\.string) == [sid])
        #expect(harness.log.count(of: "session/window") == windowsBefore)
        #expect(model.sessionSummary(for: sid)?.title == retryTitle)
        print("hidden retry errors=\(errorParams.count) successes=\(successParams.count)")
    }

    @MainActor @Test func gatedEmptyWindowAcceptsOmissionWithoutReinsertion() async throws {
        let rig = try SessionWindowRig(count: 3)
        try await rig.connect()
        await rig.enter()
        let frozenIDs = rig.ids
        let removed = try #require(frozenIDs.first)
        let survivor = try #require(frozenIDs.dropFirst().first)
        let originalRoute = rig.harness.factory.route
        rig.harness.factory.route = { method, params in
            let rows = params?["rows"]?.number.map(Int.init)
            if method == "session/window", rows == 0 {
                return .object([
                    "ids": .array(frozenIDs.map(JSONValue.string)),
                    "rows": .array([]),
                ])
            }
            return originalRoute(method, params)
        }

        rig.harness.factory.connection(0).gate("session/window")
        defer { rig.harness.factory.connection(0).ungate("session/window") }
        rig.model.setVisibleSessionRows(projectKey: PK, ids: [survivor])
        let cursor = rig.harness.log.cursor()
        rig.harness.factory.connection(0).emit(catalogChanged([PK]))
        let parked = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/window" && $0.stage == "parked"
        })
        #expect(parked.stage == "parked")

        var rows = rig.dataset.value
        let survivorRow = try #require(rows.first { $0["id"]?.string == survivor })
        guard case var .object(survivorObject) = survivorRow else {
            throw KernelError.invalidResponse
        }
        survivorObject["title"] = .string("accepted survivor title")
        rows.removeAll { $0["id"]?.string == removed }
        if let survivorIndex = rows.firstIndex(where: { $0["id"]?.string == survivor }) {
            rows[survivorIndex] = .object(survivorObject)
        }
        rig.dataset.set(rows)

        await rig.model.loadSession(projectKey: PK, sessionId: removed)
        #expect(rig.model.sessionSummary(for: removed) == nil)
        rig.model.setVisibleSessionRows(projectKey: PK, ids: [survivor])

        var reinserted = false
        var cancellations: Set<AnyCancellable> = []
        rig.model.sessionOrderPublisher.sink { order in
            if (order[PK] ?? []).contains(removed) { reinserted = true }
        }.store(in: &cancellations)
        rig.harness.factory.connection(0).ungate("session/window")
        try #require(await awaitPublished("accepted survivor", rig.model.$sessionRowsById) { rows in
            rows[survivor]?.title == "accepted survivor title"
        })
        #expect(!reinserted)
        #expect(rig.model.sessionSummary(for: removed) == nil)
        #expect(rig.model.sessionSummary(for: survivor)?.title == "accepted survivor title")
        print("window removal removed=\(removed) survivor=\(survivor)")
        _ = cancellations
    }

    @MainActor @Test func delayedOriginalCreateReadCannotOverwriteNewerWindowRow() async throws {
        let rig = try SessionWindowRig(count: 0)
        try await rig.connect()
        await rig.enter()
        let connection = rig.harness.factory.connection(0)
        connection.gate("reply/session/list")
        defer { connection.ungate("reply/session/list") }

        rig.dataset.set([try noticeRow("before")])
        rig.calls.set([])
        let createCursor = rig.harness.log.cursor()
        let creating = Task { await rig.model.createSession(projectKey: PK, prompt: "run") }
        _ = try #require(await rig.harness.log.nextBounded(after: createCursor, timeout: 2) {
            $0.method == "reply/session/list" && $0.stage == "parked"
        })

        let hostedId = "00000000-0000-4000-8000-0000000000aa"
        let renamedRow = try noticeRow("renamed", owner: "heldByOther")
        rig.dataset.set([
            renamedRow,
            try noticeRow("hosted newer row", id: hostedId),
        ])
        await rig.model.refreshCatalog()
        let renamed = try #require(rig.model.sessionSummary(for: SID))
        try #require(renamed.title == "renamed" && renamed.owner == .heldByOther)

        connection.ungate("reply/session/list")
        _ = await creating.value
        rig.model.abandonCreatedSession(SID)
        let navigation = await rig.model.resolveSessionForNavigation(projectKey: PK, sessionId: SID)
        #expect(navigation == renamed)
        #expect(navigation?.title == "renamed")
        #expect(navigation?.owner == .heldByOther)
        #expect(rig.windowCalls.contains { $0.rows == SessionWindowRig.pageSize })
        print("delayed create preserved title=\(String(describing: navigation?.title)) owner=\(String(describing: navigation?.owner))")
    }

    @MainActor @Test func partialAcceptedOriginalWaitsForDismissalAndKeepsEditedDraft() async throws {
        let rig = try SessionWindowRig(count: 0)
        try await rig.connect()
        await rig.enter()
        let prompt = "  keep this exact prompt\n"
        let edited = "edited draft after partial acceptance"
        let second = "00000000-0000-4000-8000-000000000002"
        let connection = rig.harness.factory.connection(0)
        let sent = UnsafeBox<[String]>([])
        connection.errorRoute = { method, params in
            guard method == "session/create" else { return nil }
            let target = sent.value.isEmpty ? SID : second
            sent.set(sent.value + [params?["prompt"]?.string ?? "missing"])
            let data = try! JSONDecoder().decode(
                Wire.RpcErrorData.self,
                from: Data("{\"code\":\"INTERNAL\",\"sessionId\":\"\(target)\",\"turnAdmitted\":true}".utf8))
            return .rpc(code: -32000, message: "attach failed", data: data)
        }

        rig.model.saveCreateDraft(projectKey: PK, text: prompt)
        try #require(await rig.model.createSession(projectKey: PK, prompt: prompt) == nil)
        let saved = try #require(rig.model.createDraft(for: PK)?.text)
        try #require(saved == prompt && rig.model.createRecoveries(for: PK).first?.gone == true)
        try #require(rig.model.unknownCreates[PK]?.isEmpty != false)

        rig.dataset.set([try noticeRow("second accepted session", id: second)])
        let noticeCursor = rig.harness.log.cursor()
        connection.emit(try hostedCatalogNotice(rig))
        _ = try #require(await rig.harness.log.nextBounded(after: noticeCursor, timeout: 2) {
            $0.method == "session/window" && $0.stage == "replied"
        })

        let duplicate = await rig.model.createSession(projectKey: PK, prompt: saved)
        #expect(duplicate == nil)
        #expect(sent.value == [prompt])

        rig.model.saveCreateDraft(projectKey: PK, text: edited)
        #expect(rig.model.createDraft(for: PK)?.text == edited)
        let recovery = try #require(rig.model.createRecoveries(for: PK).first { $0.sessionId == SID })
        rig.model.dismissCreateRecovery(recovery)
        #expect(!rig.model.createRecoveries(for: PK).contains { $0.sessionId == SID })
        #expect(rig.model.createDraft(for: PK)?.text == edited)

        _ = await rig.model.createSession(projectKey: PK, prompt: edited)
        #expect(sent.value == [prompt, edited])
        print("partial create sends=\(sent.value.count) editedDraft=\(rig.model.createDraft(for: PK)?.text ?? "missing")")
    }

    @MainActor @Test func firstWindowErrorWaitsForExplicitWindow30Retry() async throws {
        let rig = try SessionWindowRig(count: 2)
        try await rig.connect()
        let connection = rig.harness.factory.connection(0)
        connection.errorRoute = { method, _ in
            method == "session/window"
                ? .rpc(code: -32000, message: "first summary unavailable", data: nil)
                : nil
        }
        await rig.enter()
        try #require(rig.model.projectListErrors[PK] != nil)

        connection.errorRoute = { _, _ in nil }
        rig.calls.set([])
        connection.emit(try hostedCatalogNotice(rig))
        try #require(await awaitPublished("first membership received", rig.model.sessionOrderPublisher, deadlineNs: 2_000_000_000) {
            Set($0[PK] ?? []) == Set(rig.ids)
        })
        #expect(rig.model.projectListErrors[PK] != nil)
        let zeroCalls = rig.windowCalls.filter { $0.rows == 0 }
        #expect(!zeroCalls.isEmpty)
        #expect(zeroCalls.allSatisfy { $0.project == PK })
        #expect(rig.windowCalls.allSatisfy { $0.rows == 0 })

        await rig.model.retryProjectDirectory(PK)
        try #require(rig.model.projectListErrors[PK] == nil)
        let fullCalls = rig.windowCalls.filter { $0.rows == SessionWindowRig.pageSize }
        #expect(fullCalls.count == 1)
        #expect(fullCalls.first?.project == PK)
        try rig.expectLoadedRows(upTo: 2)
        print("explicit first-window retry zero=\(zeroCalls.count) full=\(fullCalls.count) rows=\(String(describing: fullCalls.first?.rows))")
    }

    @MainActor @Test func chainedVisibleRetryReplacementsKeepOnlyLatestOutcome() async throws {
        let c = SID
        let d = "22222222-1111-4222-8333-555555555555"
        let h = "33333333-1111-4222-8333-555555555555"
        let sentryId = "44444444-1111-4222-8333-555555555555"
        let cases = [(replacements: 3, terminalFailure: false),
                     (replacements: 5, terminalFailure: true)]

        for step in cases {
            let rig = try SessionWindowRig(count: 0)
            let initialC = try noticeRow("trusted chained C", owner: "thisServer", id: c)
            let initialD = try noticeRow("trusted chained D", owner: "thisServer", id: d)
            let healthyRow = try noticeRow("healthy chained sibling", owner: "thisServer", id: h)
            let expectedInitialC = try SessionWindowRig.expectedSummary(initialC)
            let expectedInitialD = try SessionWindowRig.expectedSummary(initialD)
            let expectedHealthy = try SessionWindowRig.expectedSummary(healthyRow)
            rig.dataset.set([initialC, initialD])
            try await rig.connect()
            rig.model.claimProjectSurface(projectKey: PK, owner: "directory")
            await rig.enter()
            let conn = rig.harness.factory.connection(0)
            #expect(await awaitPublished("trusted initial C and D", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
                $0[c] == expectedInitialC && $0[d] == expectedInitialD
            })

            rig.model.setVisibleSessionRows(projectKey: PK, ids: [c, d])
            let initialInputs = UnsafeBox<[[String]]>([])
            conn.errorRoute = { method, params in
                guard method == "session/list" else { return nil }
                let ids = params?["sessionIds"]?.array?.compactMap(\.string) ?? []
                initialInputs.set(initialInputs.value + [ids])
                return .rpc(code: -32000, message: "initial visible denial", data: nil)
            }
            conn.emit(try hostedCatalogNotice(rig))
            #expect(await awaitPublished("C and D fail in one visible batch", rig.model.$sessionRowErrors, deadlineNs: 2_000_000_000) {
                $0[PK]?[c]?.contains("initial visible denial") == true
                    && $0[PK]?[d]?.contains("initial visible denial") == true
            })
            #expect(initialInputs.value == [[c, d]])
            conn.errorRoute = { _, _ in nil }
            rig.calls.set([])

            conn.gate("reply/session/list")
            defer { conn.ungate() }
            let retryCursor = rig.harness.log.cursor()
            let retry = Task { await rig.model.loadSession(projectKey: PK, sessionId: c) }
            _ = try #require(await rig.harness.log.nextBounded(after: retryCursor, timeout: 2) {
                $0.method == "reply/session/list" && $0.stage == "parked"
            })
            #expect(rig.listCalls.map(\.ids) == [[c]])
            rig.calls.set([])

            let replacementInputs = UnsafeBox<[[String]]>([])
            let cReplacementReads = UnsafeBox(0)
            conn.errorRoute = { method, params in
                guard method == "session/list" else { return nil }
                let ids = params?["sessionIds"]?.array?.compactMap(\.string) ?? []
                replacementInputs.set(replacementInputs.value + [ids])
                if ids.contains(c) {
                    cReplacementReads.set(cReplacementReads.value + 1)
                    if step.terminalFailure && cReplacementReads.value == step.replacements {
                        return .rpc(code: -32000, message: "terminal chained replacement denial", data: nil)
                    }
                }
                return nil
            }

            var readTasks: [Task<[Wire.SessionSummary], Error>] = []
            var finalTitle = ""
            var finalSummary: Wire.SessionSummary?
            var terminalRawError: String?
            for stage in 1...step.replacements {
                var rows = rig.dataset.value
                let cIndex = try #require(rows.firstIndex { $0["id"]?.string == c })
                finalTitle = stage == step.replacements
                    ? "final chained body \(step.replacements)"
                    : "stale chained body \(stage)"
                let owner = stage == step.replacements || stage % 2 == 1 ? "heldByOther" : "thisServer"
                guard case var .object(fields) = rows[cIndex] else { throw KernelError.invalidResponse }
                fields["title"] = .string(finalTitle)
                fields["owner"] = .object(["kind": .string(owner)])
                fields["updatedAt"] = .string("2026-12-09T10:0\(stage):00.000Z")
                rows[cIndex] = .object(fields)
                if stage == 1 && !rows.contains(where: { $0["id"]?.string == h }) {
                    rows.append(healthyRow)
                }
                rig.dataset.set(rows)
                if stage == step.replacements {
                    finalSummary = try SessionWindowRig.expectedSummary(rows[cIndex])
                }

                let listCursor = rig.harness.log.cursor()
                conn.gate("reply/session/window/0")
                if stage == step.replacements {
                    conn.gate("session/list")
                    conn.ungateFutureOnly("reply/session/list")
                }
                let windowCursor = rig.harness.log.cursor()
                conn.emit(try hostedCatalogNotice(rig))
                _ = try #require(await rig.harness.log.nextBounded(after: windowCursor, timeout: 2) {
                    $0.method == "reply/session/window/0" && $0.stage == "parked"
                })
                conn.ungate("reply/session/window/0")

                if stage == step.replacements {
                    _ = try #require(await rig.harness.log.nextBounded(after: listCursor, timeout: 2) {
                        $0.method == "session/list" && $0.stage == "parked"
                    })
                } else {
                    _ = try #require(await rig.harness.log.nextBounded(after: listCursor, timeout: 2) {
                        $0.method == "reply/session/list" && $0.stage == "parked"
                    })
                }
                rig.model.setVisibleSessionRows(projectKey: PK, ids: [c, d])
                readTasks.append(try #require(rig.model.directoryRowReadTask(sessionId: c)))

                if stage == step.replacements {
                    conn.ungate("session/list")
                    if step.terminalFailure {
                        #expect(await awaitPublished("terminal chained replacement denial", rig.model.$sessionRowErrors, deadlineNs: 2_000_000_000) {
                            $0[PK]?[c]?.contains("terminal chained replacement denial") == true
                        })
                        terminalRawError = try #require(rig.model.sessionRowError(projectKey: PK, sessionId: c))
                    } else {
                        let expected = try #require(finalSummary)
                        #expect(await awaitPublished("newest chained body installed before stale releases", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
                            $0[c] == expected
                        })
                    }
                }
            }

            conn.ungate()
            await retry.value
            for readTask in readTasks {
                _ = try? await readTask.value
            }

            let expectedInputs = [[h, c]] + Array(repeating: [c], count: step.replacements - 1)
            #expect(replacementInputs.value == expectedInputs)
            #expect(replacementInputs.value.allSatisfy { !$0.contains(d) })
            #expect(replacementInputs.value.filter { $0.contains(h) } == [[h, c]])
            let dSummary = try #require(rig.model.sessionSummary(for: d))
            let dError = try #require(rig.model.sessionRowError(projectKey: PK, sessionId: d))
            #expect(dSummary == expectedInitialD)
            #expect(dError.contains("initial visible denial"))
            #expect(!dError.contains("terminal chained replacement denial"))
            #expect(rig.model.sessionSummary(for: h) == expectedHealthy)

            let expectedC = step.terminalFailure ? expectedInitialC : try #require(finalSummary)
            let finalCache = try #require(rig.model.sessionSummary(for: c))
            #expect(finalCache == expectedC)
            let finalRowError = rig.model.sessionRowError(projectKey: PK, sessionId: c)
            if step.terminalFailure {
                let terminal = try #require(terminalRawError)
                #expect(finalRowError == terminal)
                #expect(finalRowError?.contains("terminal chained replacement denial") == true)
                #expect(finalRowError?.contains("initial visible denial") == false)
            } else {
                #expect(finalRowError == nil)
            }

            if step.terminalFailure {
                let terminal = try #require(terminalRawError)
                let originalDRow = rig.model.sessionRowsById[d]
                let originalDError = rig.model.sessionRowError(projectKey: PK, sessionId: d)
                #expect(originalDError?.contains("initial visible denial") == true)

                let settledInputs = replacementInputs.value
                let windowsBefore = rig.windowCalls.count
                let sentry = try noticeRow("settled chain sentry", owner: "thisServer", id: sentryId)
                let expectedSentry = try SessionWindowRig.expectedSummary(sentry)
                rig.dataset.set(rig.dataset.value + [sentry])
                conn.emit(try hostedCatalogNotice(rig))
                #expect(await awaitPublished("post-terminal sentry completed", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
                    $0[sentryId] == expectedSentry
                })
                #expect(replacementInputs.value == settledInputs + [[sentryId]])
                #expect(!replacementInputs.value.dropFirst(settledInputs.count).contains { $0.contains(c) || $0.contains(d) })
                #expect(rig.windowCalls.count == windowsBefore + 1)
                #expect(rig.windowCalls.last?.rows == 0)

                let settledCache = try #require(rig.model.sessionSummary(for: c))
                #expect(settledCache == expectedC)
                #expect(rig.model.sessionRowError(projectKey: PK, sessionId: c) == terminal)
                #expect(rig.model.sessionRowsById[d] == originalDRow)
                #expect(rig.model.sessionRowError(projectKey: PK, sessionId: d) == originalDError)
                print("chain replacements=\(step.replacements) terminal=true requests=\(replacementInputs.value) title=\(settledCache.title) owner=\(String(describing: settledCache.owner)) error=\(String(describing: terminal)) sentryWindows=\(rig.windowCalls.count - windowsBefore)")
            } else {
                let inputsBeforeSelection = replacementInputs.value
                let windowsBeforeSelection = rig.windowCalls.count
                let selected = try #require(await rig.model.resolveSessionForNavigation(projectKey: PK, sessionId: c))
                #expect(selected == expectedC)
                #expect(replacementInputs.value == inputsBeforeSelection)
                #expect(rig.windowCalls.count == windowsBeforeSelection)
                print("chain replacements=\(step.replacements) terminal=false requests=\(replacementInputs.value) title=\(selected.title) owner=\(String(describing: selected.owner)) error=nil sentryWindows=0")
            }
        }
    }

    @MainActor @Test func overlappingNoticeFailureKeepsCachedRowAndStopsTerminalStorm() async throws {
        let rig = try SessionWindowRig(count: 0)
        let cachedTitle = "trusted cached original"
        let obsoleteTitle = "obsolete retry body"
        rig.dataset.set([try noticeRow(cachedTitle, owner: "thisServer", id: SID)])
        try await rig.connect()
        await rig.enter()
        let conn = rig.harness.factory.connection(0)
        let cached = await awaitPublished("cached original row", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
            $0[SID]?.title == cachedTitle && $0[SID]?.owner == .thisServer
        }
        #expect(cached)

        rig.model.setVisibleSessionRows(projectKey: PK, ids: [SID])
        conn.errorRoute = { method, _ in
            method == "session/list"
                ? .rpc(code: -32000, message: "original denial", data: nil)
                : nil
        }
        conn.emit(try hostedCatalogNotice(rig))
        let sawOriginalError = await awaitPublished("original denial", rig.model.$sessionRowErrors, deadlineNs: 2_000_000_000) {
            $0[PK]?[SID]?.contains("original denial") == true
        }
        #expect(sawOriginalError)
        conn.errorRoute = { _, _ in nil }

        guard case var .object(obsoleteObject) = try noticeRow(obsoleteTitle, owner: "heldByOther", id: SID) else {
            throw KernelError.invalidResponse
        }
        obsoleteObject["updatedAt"] = .string("2026-12-09T10:00:00.000Z")
        let obsoleteRow: JSONValue = .object(obsoleteObject)
        rig.dataset.set([obsoleteRow])

        conn.gate("reply/session/list")
        defer { conn.ungate() }
        let retryCursor = rig.harness.log.cursor()
        let retry = Task { await rig.model.loadSession(projectKey: PK, sessionId: SID) }
        _ = try #require(await rig.harness.log.nextBounded(after: retryCursor, timeout: 2) {
            $0.method == "reply/session/list" && $0.stage == "parked"
        })
        conn.ungateFutureOnly("reply/session/list")

        conn.gate("session/list")
        let listInputs = UnsafeBox<[[String]]>([])
        conn.errorRoute = { method, params in
            guard method == "session/list" else { return nil }
            let ids = params?["sessionIds"]?.array?.compactMap(\.string) ?? []
            listInputs.set(listInputs.value + [ids])
            return ids.contains(SID)
                ? .rpc(code: -32000, message: "replacement denial", data: nil)
                : nil
        }
        let replacementCursor = rig.harness.log.cursor()
        conn.emit(catalogChanged([PK], hostedRows: []))
        _ = try #require(await rig.harness.log.nextBounded(after: replacementCursor, timeout: 2) {
            $0.method == "session/list" && $0.stage == "parked"
        })
        let parkedError = try #require(rig.model.sessionRowError(projectKey: PK, sessionId: SID))
        #expect(parkedError.contains("original denial"))
        #expect(!parkedError.contains("replacement denial"))

        conn.ungate("session/list")
        let sawReplacementError = await awaitPublished("replacement denial", rig.model.$sessionRowErrors, deadlineNs: 2_000_000_000) {
            $0[PK]?[SID]?.contains("replacement denial") == true
        }
        #expect(sawReplacementError)

        conn.ungate("reply/session/list")
        await retry.value
        let cacheAfterObsolete = try #require(rig.model.sessionSummary(for: SID))
        #expect(cacheAfterObsolete.title == cachedTitle)
        #expect(cacheAfterObsolete.owner == .thisServer)
        let errorAfterObsolete = try #require(rig.model.sessionRowError(projectKey: PK, sessionId: SID))
        #expect(errorAfterObsolete.contains("replacement denial"))
        #expect(!errorAfterObsolete.contains("original denial"))
        #expect(listInputs.value == [[SID]])
        let cAttemptsBeforeStorm = listInputs.value.filter { $0.contains(SID) }.count

        let sentryId = "44444444-1111-4222-8333-555555555555"
        let sentry = try noticeRow("terminal storm sentry", owner: "thisServer", id: sentryId)
        let expectedSentry = try SessionWindowRig.expectedSummary(sentry)
        let windows = UnsafeBox(0)
        let originalRoute = conn.route
        conn.route = { method, params in
            if method == "session/window" {
                windows.set(windows.value + 1)
                if windows.value == 2 { rig.dataset.set([sentry] + rig.dataset.value) }
            }
            return originalRoute(method, params)
        }

        rig.calls.set([])
        conn.gate("session/window")
        let mark = rig.harness.log.cursor()
        conn.emit(catalogChanged([PK], hostedRows: []))
        _ = try #require(await rig.harness.log.nextBounded(after: mark, timeout: 2) {
            $0.method == "session/window" && $0.stage == "parked"
        })
        for _ in 0..<8 { conn.emit(catalogChanged([PK], hostedRows: [])) }
        let marker = "00000000-1111-4222-8333-444444444444"
        conn.emit(.sessionEvent(sessionEvent("turn/started", sessionId: marker)))
        let consumed = await awaitPublished("notice stream consumed", rig.model.$runningSessions, deadlineNs: 2_000_000_000) {
            $0.contains(marker)
        }
        #expect(consumed)
        conn.ungate("session/window")
        let sentryInstalled = await awaitPublished("second window sentry body", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
            $0[sentryId] == expectedSentry
        }
        #expect(sentryInstalled)

        let inputs = listInputs.value
        let finalError = try #require(rig.model.sessionRowError(projectKey: PK, sessionId: SID))
        let finalCache = try #require(rig.model.sessionSummary(for: SID))
        #expect(windows.value == 2)
        #expect(rig.windowCalls.map(\.rows) == [0, 0])
        #expect(rig.listCalls.map(\.ids) == [[sentryId]])
        #expect(inputs.count == 2)
        #expect(inputs == [[SID], [sentryId]])
        #expect(inputs.filter { $0.contains(SID) }.count == cAttemptsBeforeStorm)
        #expect(finalError == errorAfterObsolete)
        #expect(finalCache == cacheAfterObsolete)
        print("overlap inputs=\(inputs) windows=\(rig.windowCalls.map(\.rows)) lists=\(rig.listCalls.map(\.ids)) title=\(finalCache.title) owner=\(String(describing: finalCache.owner)) error=\(finalError)")
    }

    @MainActor @Test func newerExplicitRetryBeatsOlderWindowInEitherDeliveryOrder() async throws {
        @MainActor func prepareErroredRig() async throws -> SessionWindowRig {
            let rig = try SessionWindowRig(count: 0)
            rig.dataset.set([try noticeRow("earlier")])
            try await rig.connect()
            await rig.enter()
            let connection = rig.harness.factory.connection(0)
            rig.model.setVisibleSessionRows(projectKey: PK, ids: [SID])
            connection.errorRoute = { method, _ in
                method == "session/list"
                    ? .rpc(code: -32000, message: "original denial", data: nil)
                    : nil
            }
            connection.emit(try hostedCatalogNotice(rig))
            let sawError = await awaitPublished("original row error", rig.model.$sessionRowErrors, deadlineNs: 2_000_000_000) {
                $0[PK]?[SID] != nil
            }
            #expect(sawError)
            connection.errorRoute = { _, _ in nil }
            return rig
        }

        @MainActor func runSuccessfulRetry(pointFirst: Bool) async throws {
            let rig = try await prepareErroredRig()
            let connection = rig.harness.factory.connection(0)
            rig.calls.set([])
            connection.gate("reply/session/window/30")
            connection.gate("reply/session/list")
            defer { connection.ungate() }
            let refreshCursor = rig.harness.log.cursor()
            let refreshing = Task { await rig.model.refreshCatalog() }
            _ = try #require(await rig.harness.log.nextBounded(after: refreshCursor, timeout: 2) {
                $0.method == "reply/session/window/30" && $0.stage == "parked"
            })
            rig.dataset.set([try noticeRow("later manual proof", owner: "heldByOther")])
            let retryCursor = rig.harness.log.cursor()
            let retry = Task { await rig.model.loadSession(projectKey: PK, sessionId: SID) }
            _ = try #require(await rig.harness.log.nextBounded(after: retryCursor, timeout: 2) {
                $0.method == "reply/session/list" && $0.stage == "parked"
            })
            if pointFirst {
                connection.ungate("reply/session/list")
                await retry.value
                connection.ungate("reply/session/window/30")
                await refreshing.value
            } else {
                connection.ungate("reply/session/window/30")
                await refreshing.value
                connection.ungate("reply/session/list")
                await retry.value
            }
            let selected = try #require(await rig.model.resolveSessionForNavigation(projectKey: PK, sessionId: SID))
            #expect(selected.title == "later manual proof")
            #expect(selected.owner == .heldByOther)
            #expect(rig.listCalls.map(\.ids) == [[SID]])
            print("retry order pointFirst=\(pointFirst) title=\(selected.title) owner=\(String(describing: selected.owner))")
        }

        try await runSuccessfulRetry(pointFirst: true)
        try await runSuccessfulRetry(pointFirst: false)

        let rig = try await prepareErroredRig()
        let connection = rig.harness.factory.connection(0)
        connection.gate("reply/session/window/30")
        defer { connection.ungate() }
        let listAttempts = UnsafeBox<[[String]]>([])
        connection.errorRoute = { method, params in
            guard method == "session/list" else { return nil }
            let ids = params?["sessionIds"]?.array?.compactMap(\.string) ?? []
            listAttempts.set(listAttempts.value + [ids])
            return ids == [SID]
                ? .rpc(code: -32000, message: "retry denial", data: nil)
                : nil
        }
        let refreshCursor = rig.harness.log.cursor()
        let refreshing = Task { await rig.model.refreshCatalog() }
        _ = try #require(await rig.harness.log.nextBounded(after: refreshCursor, timeout: 2) {
            $0.method == "reply/session/window/30" && $0.stage == "parked"
        })
        await rig.model.loadSession(projectKey: PK, sessionId: SID)
        connection.ungate("reply/session/window/30")
        await refreshing.value
        let retryError = try #require(rig.model.sessionRowError(projectKey: PK, sessionId: SID))
        #expect(retryError.contains("retry denial"))
        #expect(!retryError.contains("original denial"))
        #expect(listAttempts.value == [[SID]])

        rig.calls.set([])
        rig.model.setVisibleSessionRows(projectKey: PK, ids: [SID])
        let zeroCursor = rig.harness.log.cursor()
        connection.emit(try hostedCatalogNotice(rig))
        _ = try #require(await rig.harness.log.nextBounded(after: zeroCursor, timeout: 2) {
            $0.method == "session/window" && $0.stage == "replied"
        })
        #expect(rig.listCalls.isEmpty)

        let sentryId = "33333333-0000-4000-8000-0000000000aa"
        let sentry = try noticeRow("zero window sentry", id: sentryId)
        rig.dataset.set([sentry] + rig.dataset.value)
        rig.model.setVisibleSessionRows(projectKey: PK, ids: [SID, sentryId])
        connection.emit(try hostedCatalogNotice(rig))
        let sentryInstalled = await awaitPublished("zero window sentry body", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
            $0[sentryId] != nil
        }
        #expect(sentryInstalled)
        #expect(rig.listCalls.map(\.ids) == [[sentryId]])
        #expect(listAttempts.value.filter { $0 == [SID] }.count == 1)
        let retainedError = try #require(rig.model.sessionRowError(projectKey: PK, sessionId: SID))
        #expect(retainedError.contains("retry denial"))
        #expect(!retainedError.contains("original denial"))
        print("failed retry retained latest error; zero-window targeted reads=\(rig.listCalls.map(\.ids))")
    }

    @MainActor @Test func coldLargeFirstWindowFetchesOnlyNoticeHead() async throws {
        let rig = try SessionWindowRig(count: 0)
        let serverRows = try SessionWindowRig.makeDirectoryRows(121, rig.template)
        let removedId = try #require(serverRows[7]["id"]?.string)
        rig.dataset.set(serverRows)
        try await rig.connect()

        let connection = rig.harness.factory.connection(0)
        connection.gate("reply/session/window/30")
        defer { connection.ungate() }
        rig.model.claimProjectSurface(projectKey: PK, owner: "visible")
        let entryCursor = rig.harness.log.cursor()
        let entry = Task { await rig.model.openProject(PK) }
        _ = try #require(await rig.harness.log.nextBounded(after: entryCursor, timeout: 2) {
            $0.method == "reply/session/window/30" && $0.stage == "parked"
        })

        let createdId = "22222222-0000-4000-8000-0000000000cc"
        guard case var .object(createdObject) = try noticeRow("other device created C", id: createdId) else {
            throw KernelError.invalidResponse
        }
        createdObject["updatedAt"] = .string("2026-12-01T00:00:00.000Z")
        let created = JSONValue.object(createdObject)
        var nextServerRows = serverRows
        nextServerRows.remove(at: 7)
        rig.dataset.set([created] + nextServerRows)
        connection.emit(try hostedCatalogNotice(rig))
        let discovered = await awaitPublished("created head discovered before first window", rig.model.sessionOrderPublisher, deadlineNs: 350_000_000) {
            ($0[PK] ?? []).first == createdId
        }
        connection.ungate("reply/session/window/30")
        await entry.value
        #expect(discovered)
        let loadedCreated = await awaitPublished("created head body", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
            $0[createdId] != nil
        }
        #expect(loadedCreated)

        let expectedServerIds = nextServerRows.compactMap { $0["id"]?.string }
        #expect(expectedServerIds.count == 120)
        #expect(!expectedServerIds.contains(removedId))
        #expect(rig.model.sessionOrder[PK] == [createdId] + expectedServerIds)
        #expect(rig.windowCalls.map(\.rows) == [30, 0])
        for windowCall in rig.windowCalls {
            #expect(windowCall.project == PK)
            #expect(windowCall.ids.isEmpty)
        }

        #expect(rig.listCalls.count == 1)
        let listCall = try #require(rig.listCalls.first)
        #expect(listCall.project == PK)
        #expect(listCall.rows == nil)
        #expect(listCall.ids == [createdId])
        let expectedCreated = try SessionWindowRig.expectedSummary(created)
        let createdSummary = try #require(rig.model.sessionSummary(for: createdId))
        #expect(createdSummary.title == expectedCreated.title)
        #expect(createdSummary == expectedCreated)
        #expect(rig.model.sessionSummary(for: removedId) == nil)
        var originalPrefixCount = 0
        for row in serverRows.prefix(30) {
            let id = try #require(row["id"]?.string)
            guard id != removedId else {
                #expect(rig.model.sessionSummary(for: id) == nil)
                continue
            }
            originalPrefixCount += 1
            let expected = try SessionWindowRig.expectedSummary(row)
            let actual = try #require(rig.model.sessionSummary(for: id))
            #expect(actual.title == expected.title)
            #expect(actual == expected)
        }
        #expect(originalPrefixCount == 29)
        #expect(rig.model.sessionRowsById.count == 30)
        for row in serverRows.dropFirst(30) {
            let id = try #require(row["id"]?.string)
            #expect(rig.model.sessionSummary(for: id) == nil)
        }
        print("cold large window listCalls=\(rig.listCalls.map(\.ids)) removedAbsent=\(rig.model.sessionSummary(for: removedId) == nil)")
    }

    @MainActor @Test func placeholderTapKeepsSiblingFromNoticeBatch() async throws {
        let rig = try SessionWindowRig(count: 0)
        try await rig.connect()
        await rig.enter()
        let items = try SessionWindowRig.makeDirectoryRows(3, rig.template)
        let newest = try #require(items[0]["id"]?.string)
        let tappedId = try #require(items[1]["id"]?.string)
        let siblingId = try #require(items[2]["id"]?.string)
        let connection = rig.harness.factory.connection(0)
        connection.gate("reply/session/list")
        defer { connection.ungate() }

        rig.dataset.set(Array(items[1...2]))
        let firstCursor = rig.harness.log.cursor()
        connection.emit(try hostedCatalogNotice(rig))
        _ = try #require(await rig.harness.log.nextBounded(after: firstCursor, timeout: 2) {
            $0.method == "reply/session/list" && $0.stage == "parked"
        })
        connection.ungateFutureOnly("reply/session/list")

        rig.dataset.set(items)
        connection.emit(try hostedCatalogNotice(rig))
        let installedNewest = await awaitPublished("newest notice row", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
            $0[newest] != nil
        }
        #expect(installedNewest)
        #expect(rig.model.sessionSummary(for: tappedId) == nil)
        #expect(rig.model.sessionSummary(for: siblingId) == nil)

        let tapped = Task { await rig.model.loadSession(projectKey: PK, sessionId: tappedId) }
        _ = await awaitPublished("tapped placeholder before original batch", rig.model.$sessionRowsById, deadlineNs: 200_000_000) {
            $0[tappedId] != nil
        }
        connection.ungate("reply/session/list")
        await tapped.value
        let siblingPopulated = await awaitPublished("sibling survived original batch", rig.model.$sessionRowsById, deadlineNs: 350_000_000) {
            $0[siblingId] != nil
        }
        let tappedExpected = try SessionWindowRig.expectedSummary(items[1])
        let siblingExpected = try SessionWindowRig.expectedSummary(items[2])
        let tappedSummary = try #require(rig.model.sessionSummary(for: tappedId))
        #expect(tappedSummary.title == tappedExpected.title)
        #expect(tappedSummary == tappedExpected)
        #expect(siblingPopulated)
        let siblingSummary = try #require(rig.model.sessionSummary(for: siblingId))
        #expect(siblingSummary.title == siblingExpected.title)
        #expect(siblingSummary == siblingExpected)
        print("placeholder handoff tappedTitle=\(tappedSummary.title) siblingTitle=\(siblingSummary.title)")
    }

    @MainActor @Test func replacementDeliveredFirstCanCompleteTap() async throws {
        let rig = try SessionWindowRig(count: 31)
        try await rig.connect()
        await rig.enter()
        await rig.model.loadMoreSessions(projectKey: PK)
        await rig.model.refreshCatalog()
        let target = try #require(rig.ids.last)
        let replacementTitle = "external owner"
        let connection = rig.harness.factory.connection(0)

        rig.calls.set([])
        connection.gate("reply/session/list")
        defer { connection.ungate() }

        let firstCursor = rig.harness.log.cursor()
        let completion = TapCompletion()
        let tap = Task {
            let selected = await rig.model.resolveSessionForNavigation(projectKey: PK, sessionId: target)
            completion.finished = true
            return selected
        }

        _ = try #require(await rig.harness.log.nextBounded(after: firstCursor, timeout: 2) {
            $0.method == "reply/session/list" && $0.stage == "parked"
        })

        connection.ungateFutureOnly("reply/session/list")
        connection.gate("session/list")
        let secondCursor = rig.harness.log.cursor()
        rig.model.setVisibleSessionRows(projectKey: PK, ids: [target])

        var rows = rig.dataset.value
        guard case var .object(changed) = rows.removeLast() else {
            throw KernelError.invalidResponse
        }
        changed["owner"] = .object(["kind": .string("heldByOther")])
        changed["title"] = .string(replacementTitle)
        changed["updatedAt"] = .string("2026-12-09T10:00:00.000Z")
        rows.insert(.object(changed), at: 0)
        rig.dataset.set(rows)
        connection.emit(try hostedCatalogNotice(rig))

        _ = try #require(await rig.harness.log.nextBounded(after: secondCursor, timeout: 2) {
            $0.method == "session/list" && $0.stage == "parked"
        })
        connection.ungate("session/list")

        try #require(await awaitPublished("replacement installed while obsolete reply withheld", rig.model.$sessionRowsById, deadlineNs: 2_000_000_000) {
            $0[target]?.owner == .heldByOther && $0[target]?.title == replacementTitle
        })
        let resolvedBeforeObsoleteReply = await awaitPublished("replacement can resolve current tap", completion.$finished, deadlineNs: 350_000_000) { $0 }

        #expect(resolvedBeforeObsoleteReply)
        #expect(rig.listCalls.map(\.ids) == [[target], [target]])

        connection.ungate("reply/session/list")
        let selected = await tap.value
        #expect(selected?.title == replacementTitle)
        #expect(selected?.owner == .heldByOther)
        print("wire=\(rig.calls.value) resolvedBeforeObsoleteReply=\(resolvedBeforeObsoleteReply) title=\(String(describing: selected?.title)) owner=\(String(describing: selected?.owner))")
    }
}

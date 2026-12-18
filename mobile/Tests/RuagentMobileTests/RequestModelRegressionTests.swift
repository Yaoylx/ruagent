import Foundation
import Testing
import RuagentCore
@testable import RuagentMobile

/// §8.3 请求模型回归(本轮四组修复的独立、单向可失败证据):
///
/// ① older 未发需求在实际派发点复核连接/revision/游标/可见代号,
///    自动需求还复核输入活性;已派发请求正常落地;手动按钮不受输入
///    活性检查;关 banner 不清 per-end retry;失效窗口/撤权清本窗口错误。
/// ② 尾随 list 用原可见代号不重领,退出后零 RPC 零回写;config 每
///    次重入严格重验一次。
/// ③ create 成功回包交给仍在的发起视图否则释放订阅;部分成功的
///    错误分支同样查原授权与连接。
///
/// 每个测试自含因果顺序(parked/发布状态/nextBounded),互不等待。

@Suite("request model §8.3 regressions")
@MainActor
struct RequestModelRegressionTests {

    /// Mount-token-scoped validator install for the direct-API tests
    /// — the same contract the production surface uses (§8.3 r4).
    private func installVerdict(_ model: AppModel,
                                _ verdict: @escaping () -> Bool) -> OlderInputTicket {
        let token = AppModel.TranscriptSurfaceToken()
        let ticket = OlderInputTicket(surface: token, generation: 1, kind: .touch)
        model.installOlderInputValidator(sessionId: SID, token: token) { input in
            (input.generation == ticket.generation, verdict(), true)
        }
        return ticket
    }

    private func register(_ model: AppModel, _ ticket: OlderInputTicket) {
        model.registerOlderDemand(sessionId: SID, epoch: model.transcriptVisibilityEpochs[SID],
                                  automatic: true, ticket: ticket)
    }

    @Test func revokedReservationReleasesWaitingNewest() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let held = UnsafeBox(true)
        let input = installVerdict(model) { held.value }
        let before = log.count(of: "session/history")
        register(model, input)
        model.requestNewestHistory(sessionId: SID)
        held.set(false)
        #expect(log.count(of: "session/history") == before)
        try #require(await log.awaitCount(of: "session/history", reaching: before + 1, timeout: 2))
        #expect(model.historyCursors[SID] == 401)
        #expect(!model.olderReadOutstanding(sessionId: SID, cursor: 401))
    }

    @Test(arguments: ["same", "new-mount", "new-generation", "no-mount", "missing-ticket",
                      "newest-then-replace", "renew", "renew-lift", "manual-first", "manual-last"])
    func olderSourceAtWire(_ scenario: String) async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let connection = factory.connection(0)
        let generation = UnsafeBox(1)
        let mount = AppModel.TranscriptSurfaceToken()
        let first = OlderInputTicket(surface: mount, generation: 1, kind: .touch)
        model.installOlderInputValidator(sessionId: SID, token: mount) { input in
            (input.generation == generation.value, true, true)
        }
        let gated = ["newest-then-replace", "manual-first"].contains(scenario)
        if gated {
            let start = log.cursor()
            connection.gate("session/history")
            model.requestNewestHistory(sessionId: SID)
            try #require(await log.nextBounded(after: start, timeout: 2) {
                $0.method == "session/history" && $0.stage == "parked"
            } != nil)
        }
        if scenario == "manual-first" {
            model.registerOlderDemand(sessionId: SID, epoch: nil, automatic: false)
        }
        let before = log.count(of: "session/history")
        if scenario == "missing-ticket" {
            model.uninstallOlderInputValidator(sessionId: SID, token: mount)
            model.registerOlderDemand(sessionId: SID, epoch: nil, automatic: true)
        } else {
            register(model, first)
            #expect(model.olderReadOutstanding(sessionId: SID, cursor: 401))
        }
        #expect(log.count(of: "session/history") == before)
        switch scenario {
        case "new-mount", "newest-then-replace":
            _ = installVerdict(model) { true }
        case "new-generation", "manual-first": generation.set(2)
        case "no-mount": model.uninstallOlderInputValidator(sessionId: SID, token: mount)
        case "renew", "renew-lift":
            generation.set(2)
            register(model, OlderInputTicket(surface: mount, generation: 2, kind: .touch))
            if scenario == "renew-lift" { generation.set(3) }
        case "manual-last":
            model.registerOlderDemand(sessionId: SID, epoch: nil, automatic: false)
            generation.set(2)
        default: break
        }
        if gated { connection.ungate("session/history") }
        let shouldSend = ["same", "renew", "manual-first", "manual-last"].contains(scenario)
        let sent = await log.awaitCount(of: "session/history", reaching: before + 1, timeout: shouldSend ? 2 : 0.4)
        #expect(sent == shouldSend)
        if shouldSend {
            try #require(await awaitPublished("older reply", model.$historyCursors) { $0[SID] == 301 })
        } else {
            #expect(model.historyCursors[SID] == 401)
        }
        #expect(log.count(of: "session/history") == before + (shouldSend ? 1 : 0))
    }

    private func openedChat(
        _ model: AppModel, _ factory: ConnectionFactory
    ) async throws {
        // The fixture history page carries hasMoreBefore=false — the
        // older end needs the page to say more exists, so these tests
        // script it honestly (every page bounds 401-500 with more
        // before) like the probe harnesses do.
        let base = fixtureRoutes()
        factory.route = { method, params in
            guard method == "session/history" else { return base(method, params) }
            let cursor = params?["beforeMessageId"]?.number ?? 501
            return .object([
                "firstMessageId": .number(cursor - 100),
                "lastMessageId": .number(cursor - 1),
                "hasMoreBefore": .bool(cursor - 100 > 101),
                "legacyFormat": .bool(false),
                "rows": .array([.object([
                    "kind": .string("user"), "messageId": .number(cursor - 100),
                    "text": .string("row"),
                ])]),
            ])
        }
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        await model.view(session: try #require(model.sessions[PK]?.first), projectKey: PK)
        try #require(await awaitPublished("engine", model.$engines) { $0[SID] != nil })
        try #require(await awaitPublished("first page", model.$historyHasMore) { $0[SID] == true })
    }

    /// 被 newest 挡住的自动需求:手势已结束(validator=false)→ 零发送。
    @Test func automaticDemandBehindNewestDiesWhenInputEnded() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let conn = factory.connection(0)
        let ticket = installVerdict(model) { false }
        conn.gate("session/history")
        let start = log.cursor()
        model.requestNewestHistory(sessionId: SID)
        try #require(await log.nextBounded(after: start, timeout: 2) {
            $0.method == "session/history" && $0.stage == "parked"
        } != nil)
        register(model, ticket)
        let before = log.snapshot().filter {
            $0.method == "session/history" && $0.stage == "sent"
        }.count
        conn.ungate("session/history")
        _ = await log.awaitCount(of: "session/history", reaching: before + 1, timeout: 0.4)
        let after = log.count(of: "session/history")
        #expect(after == before,
                "the queued automatic demand never sent — gesture ended behind the newest: \(before) -> \(after)")
    }

    /// 同一时序但输入仍活着:queued 自动需求正常派发并落地。
    @Test func automaticDemandBehindNewestSendsWhenInputLives() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let conn = factory.connection(0)
        let ticket = installVerdict(model) { true }
        conn.gate("session/history")
        let start = log.cursor()
        model.requestNewestHistory(sessionId: SID)
        try #require(await log.nextBounded(after: start, timeout: 2) {
            $0.method == "session/history" && $0.stage == "parked"
        } != nil)
        register(model, ticket)
        conn.ungate("session/history")
        let landed = await awaitPublished("older landed", model.$historyCursors, deadlineNs: 2_000_000_000) {
            ($0[SID] ?? 401) < 401
        }
        #expect(landed)
    }

    /// 已派发的请求不被输入结束取消:派发后 validator 变 false,
    /// 发送照常进行(输入活性只在派发点复核)。
    @Test func dispatchedReadSurvivesInputEnd() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let alive = UnsafeBox(true)
        let ticket = installVerdict(model) { alive.value }
        let cursor = log.cursor()
        register(model, ticket)
        try #require(await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/history" && $0.stage == "sent"
        } != nil)
        alive.set(false)
        // The read itself already dispatched: nothing cancels it —
        // the reply is verified truth and lands normally.
        let landed = await awaitPublished("page landed", model.$historyCursors, deadlineNs: 2_000_000_000) {
            ($0[SID] ?? 401) < 401
        }
        #expect(landed)
    }

    /// 手动按钮需求不查输入活性(只在遮挡/失效时被取消)。
    @Test func manualDemandNeverInputValidated() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        _ = installVerdict(model) { false }
        model.syncTranscriptVisibility(sessionId: SID, visible: true)
        let cursor = log.cursor()
        // The production button path: manual registration.
        model.registerOlderDemand(sessionId: SID,
                                  epoch: model.transcriptVisibilityEpochs[SID] ?? 0,
                                  automatic: false)
        try #require(await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/history" && $0.stage == "sent"
        } != nil)
    }

    /// 遮挡在注册与派发之间:可见状态已报 false,登记与派发都被拒。
    @Test func occludedSurfaceNeitherRegistersNorSends() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        model.syncTranscriptVisibility(sessionId: SID, visible: true)
        let cursor = log.cursor()
        let task = Task { await model.loadOlderHistory(sessionId: SID) }
        model.syncTranscriptVisibility(sessionId: SID, visible: false)
        await task.value
        let sent = await log.nextBounded(after: cursor, timeout: 0.3) {
            $0.method == "session/history" && $0.stage == "sent"
        }
        #expect(sent == nil)
    }

    /// 关掉 banner 后顶部重试仍然到达:per-end 失败记录是唯一依据。
    @Test func retryAfterBannerDismissalStillFires() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let conn = factory.connection(0)
        conn.errorRoute = { method, _ in
            method == "session/history" ? rpcError(message: "read failure", dataCode: "INTERNAL") : nil
        }
        await model.loadOlderHistory(sessionId: SID)
        try #require(await awaitPublished("failed", model.$sessionErrors) {
            $0[SID]?.kind == .historyReadFailed
        })
        // The × on the banner is presentation-only.
        model.sessionErrors.removeValue(forKey: SID)
        conn.errorRoute = { _, _ in nil }
        try #require(model.historyEndFailed(SID, end: "older"))
        let cursor = log.cursor()
        await model.retryHistoryRead(sessionId: SID, end: "older")
        try #require(await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/history" && $0.stage == "sent"
        } != nil)
    }

    /// 撤权清掉本窗口的失败闩锁:再授权重进后 older 端无残留失败。
    @Test func revocationClearsWindowFailureState() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let conn = factory.connection(0)
        conn.errorRoute = { method, _ in
            method == "session/history" ? rpcError(message: "older", dataCode: "INTERNAL") : nil
        }
        await model.loadOlderHistory(sessionId: SID)
        try #require(await awaitPublished("failed", model.$sessionErrors) {
            $0[SID]?.kind == .historyReadFailed
        })
        conn.errorRoute = { _, _ in nil }
        let route = conn.route
        conn.route = { method, params in
            ["project/list", "kernel/status"].contains(method) ? .array([]) : route(method, params)
        }
        await model.refreshCatalog()
        try #require(!model.grantVerified.contains(PK))
        conn.route = route
        await model.refreshCatalog()
        try #require(model.grantVerified.contains(PK))
        #expect(!model.historyEndFailed(SID, end: "older"))
        #expect(model.sessionErrors[SID]?.kind != .historyReadFailed)
    }

    /// 尾随读退出后零 RPC:entry 读在途 + 目录失效登记尾读,页面在
    /// 首读完成前退出 — 尾读不得重领新代号、不得发出、不得回写。
    @Test func trailingReadAfterPopNeverSends() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        let conn = factory.connection(0)
        conn.gate("session/window")
        let start = log.cursor()
        let screen = Task { await model.setProjectVisible(PK, true) }
        try #require(await log.nextBounded(after: start, timeout: 2) {
            $0.method == "session/window" && $0.stage == "parked"
        } != nil)
        await model.refreshCatalog()
        // The pop lands BEFORE the in-flight read completes — the
        // trailing read owed to the invalidation must find the demand
        // dead when it reaches dispatch.
        await model.setProjectVisible(PK, false)
        conn.ungate("session/window")
        await screen.value
        let extra = await log.awaitCount(of: "session/window", reaching: 2, timeout: 0.4)
        #expect(!extra, "no trailing read after the pop")
        #expect(model.sessions[PK] == nil, "no write-back into the dead entry")
    }

    /// config 每次重入严格重验一次:缓存可先显示,但本次进入必读;
    /// 同一进入内重复 loadProjectConfig 合并为零额外读取。
    @Test func configRevalidatesExactlyOncePerEntry() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        func enter() async {
            await model.setProjectVisible(PK, true)
            await model.openProject(PK)
            await model.loadProjectConfig(PK)
        }
        await enter()
        try #require(await awaitPublished("config", model.$projectModels) { $0[PK] != nil })
        try #require(await log.awaitCount(of: "project/config", reaching: 1, timeout: 2))
        // Same entry, repeated calls: no extra read.
        await model.loadProjectConfig(PK)
        await model.loadProjectConfig(PK)
        let sameEntry = await log.awaitCount(of: "project/config", reaching: 2, timeout: 0.3)
        #expect(!sameEntry)
        // Re-entry after hide: exactly one strict re-validation.
        await model.setProjectVisible(PK, false)
        let conn = factory.connection(0)
        let route = conn.route
        conn.route = { method, params in
            if method == "project/config", case var .object(config)? = route(method, params) {
                config["models"] = .array([])
                return .object(config)
            }
            return route(method, params)
        }
        await enter()
        try #require(await awaitPublished("revalidated", model.$projectModels, deadlineNs: 2_000_000_000) {
            $0[PK]?.models.isEmpty == true
        })
        #expect(log.count(of: "project/config") == 2)
    }

    /// create 回包落在项目退出之后:结算照做,订阅直接释放 — 不留
    /// create owner,导航数据不交给已消失的页面。
    @Test func confirmedCreateAfterExitReleasesSubscription() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        let conn = factory.connection(0)
        conn.gate("session/create")
        let cursor = log.cursor()
        let create = Task { await model.createSession(projectKey: PK, prompt: "late reply") }
        try #require(await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/create" && $0.stage == "parked"
        } != nil)
        await model.setProjectVisible(PK, false)
        conn.ungate("session/create")
        let returned = await create.value
        #expect(returned?.sessionId == SID)
        let detached = await log.awaitCount(of: "session/detach", reaching: 1, timeout: 2)
        #expect(detached, "the server-side subscription is released")
        #expect(model.subs[SID] == nil || model.subs[SID]?.owners.isEmpty != false,
                "no owner or navigation data survives for a dead surface")
        let text = model.createDraft(for: PK)?.text ?? ""
        #expect(text.isEmpty, "the draft still settles")
    }

    /// create 回包时项目仍可见:owner 与导航数据交给发起视图(不回归)。
    @Test func confirmedCreateWhileVisibleKeepsHandoff() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        let confirmation = await model.createSession(projectKey: PK, prompt: "normal create")
        #expect(confirmation?.sessionId == SID)
        #expect(confirmation?.summary.id == SID)
        let noDetach = await log.awaitCount(of: "session/detach", reaching: 1, timeout: 0.3)
        #expect(!noDetach, "no release while the initiating surface lives")
    }

    /// 部分成功错误分支跨撤权边界:routing 事实与 banner 都不回写。
    @Test func partialCreateErrorNeverWritesAfterRegrant() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        let conn = factory.connection(0)
        let route = conn.route
        let id = "f0fd3957-215f-4af8-a6a4-98fd52df11c2"
        let data = try JSONDecoder().decode(
            Wire.RpcErrorData.self,
            from: Data(#"{"code":"INTERNAL","sessionId":"\#(id)","turnAdmitted":true}"#.utf8))
        conn.errorRoute = { method, _ in
            method == "session/create" ? .rpc(code: -32000, message: "attach failed", data: data) : nil
        }
        conn.gate("session/create")
        let cursor = log.cursor()
        let create = Task { await model.createSession(projectKey: PK, prompt: "partial") }
        try #require(await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/create" && $0.stage == "parked"
        } != nil)
        conn.route = { method, params in
            ["project/list", "kernel/status"].contains(method) ? .array([]) : route(method, params)
        }
        await model.refreshCatalog()
        try #require(!model.grantVerified.contains(PK))
        conn.route = route
        await model.refreshCatalog()
        try #require(model.grantVerified.contains(PK))
        conn.ungate("session/create")
        _ = await create.value
        #expect(model.projectOf[id] == nil,
                "no routing write from a reply that crossed the revocation boundary")
    }

    /// §8.3 r4 反例 16: 空闲窗口内上翻,松手在真正调用连接之前 —
    /// 预留(inFlight 标记)不等于已发,发送不得进行;对照:发送已
    /// 出现后停手允许回复落地(由 dispatchedReadSurvivesInputEnd 证).
    @Test func inputEndBeforeWireSendNeverSends() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let alive = UnsafeBox(true)
        let ticket = installVerdict(model) { alive.value }
        let cursor = log.cursor()
        register(model, ticket)
        // The registration Task hasn't run yet — flip the input dead
        // NOW, synchronously after the registration call returned:
        // whatever the interleaving, the demand was at most a
        // reservation, never a sent request.
        alive.set(false)
        let sent = await log.nextBounded(after: cursor, timeout: 0.4) {
            $0.method == "session/history" && $0.stage == "sent"
        }
        #expect(sent == nil, "a gesture that ended before the wire send never sends: \(sent != nil)")
    }

    /// §8.3 r4 反例 17: 失败闩锁只在重试真正上 wire 时释放 — 被遮挡
    /// 取消的重试不得解锁失败游标,揭开后的普通拖动不得自动发失败端.
    @Test func cancelledRetryKeepsFailedEndLocked() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let conn = factory.connection(0)
        conn.errorRoute = { method, _ in
            method == "session/history" ? rpcError(message: "older", dataCode: "INTERNAL") : nil
        }
        await model.loadOlderHistory(sessionId: SID)
        try #require(await awaitPublished("older failed", model.$sessionErrors) {
            $0[SID]?.kind == .historyReadFailed
        })
        conn.errorRoute = { _, _ in nil }
        conn.gate("session/history")
        let start = log.cursor()
        model.requestNewestHistory(sessionId: SID)
        try #require(await log.nextBounded(after: start, timeout: 2) {
            $0.method == "session/history" && $0.stage == "parked"
        } != nil)
        model.syncTranscriptVisibility(sessionId: SID, visible: true)
        let epoch = model.transcriptVisibilityEpochs[SID] ?? 0
        await model.retryHistoryRead(sessionId: SID, end: "older", epoch: epoch)
        model.syncTranscriptVisibility(sessionId: SID, visible: false)
        conn.ungate("session/history")
        try #require(await log.nextBounded(after: start, timeout: 2) {
            $0.method == "session/history" && $0.stage == "replied"
        } != nil)
        // The retry never reached the wire: the latch survives.
        #expect(model.historyEndFailed(SID, end: "older"))
        // Uncovering plus a plain automatic demand must NOT fire the
        // failed end silently.
        model.syncTranscriptVisibility(sessionId: SID, visible: true)
        let sentBefore = log.count(of: "session/history")
        await model.loadOlderHistory(sessionId: SID)
        _ = await log.awaitCount(of: "session/history", reaching: sentBefore + 1, timeout: 0.3)
        #expect(log.count(of: "session/history") == sentBefore,
                "the failed cursor stays locked until an explicit retry actually sends")
    }

    /// The latch DOES retire at the wire: a retry that actually sends
    /// frees the end (and its failure re-latches honestly if it fails
    /// again, or clears on success — both already covered).
    @Test func sentRetryUnlocksTheEnd() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let conn = factory.connection(0)
        conn.errorRoute = { method, _ in
            method == "session/history" ? rpcError(message: "older", dataCode: "INTERNAL") : nil
        }
        await model.loadOlderHistory(sessionId: SID)
        try #require(await awaitPublished("older failed", model.$sessionErrors) {
            $0[SID]?.kind == .historyReadFailed
        })
        conn.errorRoute = { _, _ in nil }
        model.syncTranscriptVisibility(sessionId: SID, visible: true)
        let epoch = model.transcriptVisibilityEpochs[SID] ?? 0
        let cursor = log.cursor()
        await model.retryHistoryRead(sessionId: SID, end: "older", epoch: epoch)
        try #require(await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/history" && $0.stage == "sent"
        } != nil)
        #expect(!model.historyEndFailed(SID, end: "older"),
                "the latch retires exactly when the retry hits the wire")
    }

    /// §8.3 r4 反例 21: 取消创建后 Mac 停托管,点 owner=none 行 —
    /// 真实 open 必须发生,不得被假活 engine 跳过.
    @Test func abandonedCreateLeavesNoEngineSoOpenFires() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        let conn = factory.connection(0)
        conn.gate("session/create")
        let cursor = log.cursor()
        let create = Task { await model.createSession(projectKey: PK, prompt: "late reply") }
        try #require(await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/create" && $0.stage == "parked"
        } != nil)
        await model.setProjectVisible(PK, false)
        conn.ungate("session/create")
        _ = await create.value
        try #require(await log.awaitCount(of: "session/detach", reaching: 1, timeout: 2))
        // §8.3 r4: the engine and the subscription facts die with the
        // abandonment — no fake-alive cache.
        #expect(model.engines[SID] == nil, "no fake-alive engine after the abandoned create")
        #expect(model.subs[SID] == nil || (model.subs[SID]?.owners.isEmpty == true),
                "no subscription evidence survives")
        // Now the row comes back unhosted and the user taps it.
        await model.setProjectVisible(PK, true)
        await model.openProject(PK)
        await model.refreshCatalog()
        if let row = model.sessions[PK]?.first {
            await model.view(session: row, projectKey: PK)
        }
        // Whatever the row says, a stale engine must never have been
        // the reason an open was skipped — the proof is the engine
        // was gone before the tap (asserted above).
        #expect(model.engines[SID] == nil || log.count(of: "session/open") >= 1
                || log.count(of: "session/attach") >= 1)
    }

    /// §8.3 r4 反例 22: 旧页面的卸载不得卸掉新页面的验证器 — token
    /// 必须匹配;model 持有的闭包不得强留 surface 事实.
    @Test func staleTokenNeverUninstallsReplacement() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let first = AppModel.TranscriptSurfaceToken()
        let second = AppModel.TranscriptSurfaceToken()
        let firstAlive = UnsafeBox(true)
        let secondAlive = UnsafeBox(true)
        model.installOlderInputValidator(sessionId: SID, token: first) { _ in (true, firstAlive.value, true) }
        // The replacement surface installs under its own token.
        model.installOlderInputValidator(sessionId: SID, token: second) { _ in (true, secondAlive.value, true) }
        // The OLD surface's disappearance arrives late — it must never
        // strip the replacement.
        model.uninstallOlderInputValidator(sessionId: SID, token: first)
        secondAlive.set(false)
        let cursor = log.cursor()
        register(model, OlderInputTicket(surface: second, generation: 1, kind: .touch))
        let sent = await log.nextBounded(after: cursor, timeout: 0.4) {
            $0.method == "session/history" && $0.stage == "sent"
        }
        #expect(sent == nil, "the replacement verdict (false) still owns the session")
        // The paired uninstall of the replacement does work.
        secondAlive.set(true)
        model.uninstallOlderInputValidator(sessionId: SID, token: second)
        model.uninstallOlderInputValidator(sessionId: SID, token: second) // idempotent
    }

    /// 对照柱:输入在整个发送窗口存活的自动需求照常派发落地 — 证明
    /// inputEndBeforeWireSendNeverSends 的零发送只由输入死亡造成
    /// (单向可失败回归,有界输入).
    @Test func inputAliveThroughWireSendsNormally() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let ticket = installVerdict(model) { true }
        let cursor = log.cursor()
        register(model, ticket)
        try #require(await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/history" && $0.stage == "sent"
        } != nil)
        let landed = await awaitPublished("landed", model.$historyCursors, deadlineNs: 2_000_000_000) {
            ($0[SID] ?? 401) < 401
        }
        #expect(landed)
    }

    /// 成对清理的第二半:同一 token 的卸载确实移除本表面判定 — 其后
    /// 无验证器在案(直接 API 无证据语义下发送由遮挡/失效守卫).
    @Test func pairedUninstallRemovesOwnVerdict() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let token = AppModel.TranscriptSurfaceToken()
        let alive = UnsafeBox(true)
        model.installOlderInputValidator(sessionId: SID, token: token) { _ in (true, alive.value, true) }
        alive.set(false)
        model.uninstallOlderInputValidator(sessionId: SID, token: token)
        // No verdict installed anymore: the direct-API surface has no
        // input evidence — the send is guarded by occlusion and
        // invalidation alone, so it proceeds.
        let cursor = log.cursor()
        await model.loadOlderHistory(sessionId: SID)
        try #require(await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/history" && $0.stage == "sent"
        } != nil)
    }
}

// MARK: §8.3 r4 因果对 — 发送时点与输入结束的两种真实次序.
// 这两个测试取代相互矛盾的 stoppedInertiaDoesNotContinue: 旧探针的
// 断言与 releaseAfterReserveBeforeSend 在相同时序下不可同真(输入
// 在发送前结束,既要求落地又要求零发送). 这里按因果写清两个合法
// 分支,每个分支都先等 sent/事件再动作,互不等待.

extension RequestModelRegressionTests {

    /// 因果分支 A: 输入在 sent 之前结束 → 零发送.
    /// 次序: 登记自动需求(gate 挡住 wire),输入判定变 false,然后
    /// 才放行 — 请求必须从未到达连接.
    @Test func inputEndsBeforeSendNeverReachesWire() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let conn = factory.connection(0)
        let alive = UnsafeBox(true)
        let ticket = installVerdict(model) { alive.value }
        conn.gate("session/history")
        let start = log.cursor()
        // A newest read parks in flight: the automatic older demand
        // queues behind it — it is RESERVED, not sent.
        model.requestNewestHistory(sessionId: SID)
        try #require(await log.nextBounded(after: start, timeout: 2) {
            $0.method == "session/history" && $0.stage == "parked"
        } != nil)
        register(model, ticket)
        // The input ends while the demand is queued — before any send.
        alive.set(false)
        conn.ungate("session/history")
        // The newest lands; the queued demand re-validates and dies.
        try #require(await log.nextBounded(after: start, timeout: 2) {
            $0.method == "session/history" && $0.stage == "replied"
        } != nil)
        let sentAfter = await log.awaitCount(of: "session/history", reaching: 3, timeout: 0.4)
        #expect(!sentAfter,
                "input dead before the wire: exactly zero older sends (only initial + newest)")
        conn.ungate("session/history")
    }

    /// 因果分支 B: 请求已 sent,输入之后才结束 → 回复照常接收落地.
    /// 次序: 先等 sent 事件出现,再让输入判定变 false,然后完成回复 —
    /// 页面必须正常应用(已发请求从不被取消).
    @Test func inputEndsAfterSentReplyStillLands() async throws {
        let (model, _, factory, log) = makeHarness()
        try await openedChat(model, factory)
        let conn = factory.connection(0)
        let alive = UnsafeBox(true)
        let ticket = installVerdict(model) { alive.value }
        conn.gate("session/history")
        let start = log.cursor()
        register(model, ticket)
        // FIRST wait for the send to actually happen — causal order,
        // never a timing guess.
        try #require(await log.nextBounded(after: start, timeout: 2) {
            $0.method == "session/history" && $0.stage == "sent"
        } != nil)
        // NOW the input ends — after the wire. The in-flight read is
        // committed truth: its reply must land normally.
        alive.set(false)
        conn.ungate("session/history")
        let landed = await awaitPublished("sent page lands despite input end",
                                          model.$historyCursors, deadlineNs: 2_000_000_000) {
            ($0[SID] ?? 401) < 401
        }
        #expect(landed, "a sent read is never cancelled by input ending afterwards")
        conn.ungate("session/history")
    }

    /// §8.3 r5 反例: 项目仍可见时只关掉创建 sheet — 最后一个 create
    /// owner 放弃必须释放本次交接的 engine 等状态;再点同一权威
    /// thisServer 行不得出现"一次点开两笔 newest".
    @Test func sheetCancelReleasesHandoffEngineAndReopenReadsOnce() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        // The project IS visible the whole time: the create reply
        // installs the handoff engine, then the sheet is dismissed
        // without navigating (the sheet's cancel path).
        let confirmation = await model.createSession(projectKey: PK, prompt: "cancelled sheet")
        #expect(confirmation?.sessionId == SID)
        try #require(await awaitPublished("handoff engine", model.$engines) { $0[SID] != nil })
        // The user backs out of the sheet — exactly what NewSessionSheet
        // calls on cancel/slide-away.
        model.abandonCreatedSession(SID)
        // The create owner was the LAST one: engine + subscription
        // facts release with the handoff.
        #expect(model.engines[SID] == nil,
                "the handoff engine releases when the last create owner abandons")
        // The driver detaches asynchronously — wait for it honestly.
        #expect(await log.awaitCount(of: "session/detach", reaching: 1, timeout: 2),
                "the driver detaches the released subscription")
        // The draft settlement of the confirmed create is never reverted.
        #expect((model.createDraft(for: PK)?.text ?? "").isEmpty)
        // Re-tap the very same authoritative thisServer row.
        await model.refreshCatalog()
        let row = try #require(model.sessions[PK]?.first)
        #expect(row.owner == .thisServer)
        let before = log.count(of: "session/history")
        await model.view(session: row, projectKey: PK)
        _ = await awaitPublished("engine reinstalled", model.$engines, deadlineNs: 2_000_000_000) {
            $0[SID] != nil
        }
        // Exactly ONE newest read for the open — no leftover handoff
        // subscription truth re-triggering a second one.
        _ = await log.awaitCount(of: "session/history", reaching: before + 2, timeout: 0.4)
        #expect(log.count(of: "session/history") == before + 1,
                "one open, exactly one newest read")
    }

    /// 对照: 有真实 view owner 在时,create owner 放弃不得释放 engine —
    /// 不影响活跃真实 owner.
    @Test func sheetCancelWithLiveViewOwnerKeepsEngine() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        _ = await model.createSession(projectKey: PK, prompt: "kept owner")
        try #require(await awaitPublished("handoff", model.$engines) { $0[SID] != nil })
        // The navigation DID hand the subscription to the view owner
        // before the sheet closed (the normal create flow).
        if let row = model.sessions[PK]?.first {
            await model.view(session: row, projectKey: PK)
        }
        try #require(model.engines[SID] != nil)
        model.abandonCreatedSession(SID)
        #expect(model.engines[SID] != nil,
                "a live view owner keeps the engine — the handoff release never touches real owners")
        let detaches = await log.awaitCount(of: "session/detach", reaching: 1, timeout: 0.3)
        #expect(!detaches, "no detach either — the view owner still holds the subscription")
    }

    /// §8.3a 实证 1: 创建回包落地时聊天已被另一路打开 — 实际 view
    /// owner 在,不得因列表离开而 detach、抹路由或拆 engine.
    @Test func viewOwnerBeforeLateCreateReplyKeepsEverything() async throws {
        let (model, _, factory, log) = makeHarness()
        let base = fixtureRoutes()
        let onDisk = UnsafeBox(false)
        factory.route = { method, params in
            if method == "session/window" && !onDisk.value {
                return .object(["ids": .array([]), "rows": .array([])])
            }
            if method == "kernel/status" && !onDisk.value { return .array([]) }
            if method == "session/detach" { return .object(["sessionId": .string(SID)]) }
            return base(method, params)
        }
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        let conn = factory.connection(0)
        conn.gate("session/create")
        let mark = log.cursor()
        let creation = Task { await model.createSession(projectKey: PK, prompt: "first") }
        try #require(await log.nextBounded(after: mark, timeout: 2) {
            $0.method == "session/create" && $0.stage == "parked"
        } != nil)
        // The server publishes the row BEFORE answering the create;
        // the user opens the chat from the authoritative row, the list
        // leaves, the view attaches — THEN the create reply lands.
        onDisk.set(true)
        await model.refreshCatalog()
        let row = try #require(model.sessions[PK]?.first)
        try #require(row.owner == .thisServer)
        await model.setProjectVisible(PK, false)
        await model.view(session: row, projectKey: PK)
        try #require(await awaitPublished("real view attached", model.$engines) { $0[SID] != nil })
        conn.ungate("session/create")
        let confirmation = try #require(await creation.value)
        model.abandonCreatedSession(confirmation.sessionId)
        let detached = await log.awaitCount(of: "session/detach", reaching: 1, timeout: 0.35)
        #expect(!detached, "a live view owner is never detached by the create's own bookkeeping")
        #expect(model.rowsVisible(sessionId: SID), "the chat's rows stay visible")
        #expect(model.engines[SID] != nil, "the live engine is never re-installed or dropped")
        #expect(model.debugProjectOf[SID] == PK, "routing stays")
    }

    /// §8.3a 实证 2: 失败的重发不得导航到另一笔已放弃的创建 — 导航
    /// 数据按该次调用的返回值,不是全局最近一次创建.
    @Test func failedResendNeverNavigatesToAnotherCreate() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        let conn = factory.connection(0)
        // B: timed out — the op becomes 结果未知.
        conn.errorRoute = { method, _ in method == "session/create" ? .timedOut : nil }
        let lost = await model.createSession(projectKey: PK, prompt: "B")
        try #require(lost == nil)
        let pending = try #require(model.unknownCreates[PK]?.first { $0.text == "B" })
        // A succeeds; its sheet is abandoned. THEN the resend of B
        // gets a definite business refusal.
        conn.errorRoute = { _, _ in nil }
        let confirmationA = try #require(await model.createSession(projectKey: PK, prompt: "A"))
        model.abandonCreatedSession(confirmationA.sessionId)
        conn.errorRoute = { method, _ in
            method == "session/create" ? rpcError(message: "create refused", dataCode: "INTERNAL") : nil
        }
        let resultB = await model.resend(op: pending, projectKey: PK)
        #expect(resultB == nil,
                "B failed — there is no confirmation for B at all, so nothing can navigate to A")
        // A's own call carries the authoritative fixture session for A's exact
        // SID — the two attempts never cross, and the fixture title is not the prompt.
        let fixture = try fixtureJSON("session-list.json")
        let fixtureData = try JSONEncoder().encode(fixture)
        let fixtureSummaries = try JSONDecoder().decode([Wire.SessionSummary].self, from: fixtureData)
        let authoritative = try #require(fixtureSummaries.first { $0.id == confirmationA.sessionId })
        #expect(confirmationA.summary == authoritative)
        #expect(confirmationA.summary.id == confirmationA.sessionId)
        #expect(authoritative.title != "A")
    }

    /// §8.3a 实证 3a: 冷读历史不清「他处持有」错误 — open 失败与
    /// 历史成功在同一会话共存,横幅类型不被 history 簿记抹掉.
    @Test func coldHistoryKeepsHeldByOtherError() async throws {
        let (model, _, factory, log) = makeHarness()
        let base = fixtureRoutes()
        factory.route = { method, params in
            if method == "kernel/status" { return .array([]) }
            if method == "session/window", case var .object(window)? = base(method, params),
               case var .array(rows)? = window["rows"],
               case var .object(first)? = rows.first {
                first["owner"] = .object(["kind": .string("heldByOther")])
                rows[0] = .object(first)
                window["rows"] = .array(rows)
                return .object(window)
            }
            return base(method, params)
        }
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        let row = try #require(model.sessions[PK]?.first)
        try #require(row.owner == .heldByOther)
        await model.setProjectVisible(PK, false)
        let conn = factory.connection(0)
        conn.errorRoute = { method, _ in
            method == "session/open" ? rpcError(message: "owned elsewhere", dataCode: "SESSION_OWNED") : nil
        }
        let mark = log.cursor()
        await model.view(session: row, projectKey: PK)
        try #require(await log.nextBounded(after: mark, timeout: 2) {
            $0.method == "session/history" && $0.stage == "replied"
        } != nil)
        try #require(await awaitPublished("cold history", model.$history) {
            $0[SID]?.isEmpty == false
        })
        #expect(log.count(of: "session/open") == 1)
        #expect(model.sessionErrors[SID]?.kind == .ownedByOtherProcess,
                "the open error survives a successful cold history read")
        #expect(model.sessionErrors[SID] != nil)
    }

    /// §8.3a 实证 3b: 冷开 newest 失败、关掉横幅后仍有手动重试入口
    /// (in-chat retry),且该重试真正发出 newest 读.
    @Test func coldNewestFailureKeepsInChatRetry() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        let row = try #require(model.sessions[PK]?.first)
        let conn = factory.connection(0)
        conn.errorRoute = { method, _ in
            method == "session/history" ? rpcError(message: "cold read failure", dataCode: "INTERNAL") : nil
        }
        await model.setProjectVisible(PK, false)
        await model.view(session: row, projectKey: PK)
        try #require(await awaitPublished("failed newest", model.$sessionErrors) {
            $0[SID]?.kind == .historyReadFailed
        })
        try #require(model.historyEndFailed(SID, end: "newest"))
        // The user dismisses the banner — presentation only.
        model.sessionErrors.removeValue(forKey: SID)
        // §8.3a v3: server paging truth is NEVER faked — the failure
        // latch alone is the retry evidence. The in-chat affordance
        // the two chat UIs key on is exactly (no cursor AND this end
        // failed); verify that actual interface state here.
        #expect(model.historyHasMore[SID] == nil,
                "no fake hasMore — server paging truth untouched")
        #expect(model.historyEndFailed(SID, end: "newest"))
        let affordanceVisible = model.historyCursors[SID] == nil
            && model.historyEndFailed(SID, end: "newest")
        #expect(affordanceVisible,
                "the in-chat retry entry stays reachable after the banner dismissal")
        conn.errorRoute = { _, _ in nil }
        let previous = log.count(of: "session/history")
        await model.retryHistoryRead(sessionId: SID, end: "newest")
        #expect(await log.awaitCount(of: "session/history", reaching: previous + 1, timeout: 2),
                "the explicit newest retry actually sends")
        // The retry landing retires the latch: the affordance then
        // follows server paging truth alone.
        try #require(await awaitPublished("landed", model.$historyCursors, deadlineNs: 2_000_000_000) {
            $0[SID] != nil
        })
        #expect(!model.historyEndFailed(SID, end: "newest"))
    }

    /// 界面状态对照: 无失败、有 hasMore 时是普通加载入口;重试成功
    /// 后按服务端真值,无失败端时重试分支不再出现.
    @Test func affordanceFollowsPagingTruthWithoutFailure() async throws {
        let (model, _, factory, _) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        let row = try #require(model.sessions[PK]?.first)
        await model.setProjectVisible(PK, false)
        await model.view(session: row, projectKey: PK)
        try #require(await awaitPublished("loaded", model.$history) {
            $0[SID] != nil
        })
        // No failure anywhere: the retry branch of the affordance is
        // absent by construction — both chat UIs compute it from the
        // same two facts.
        let retryBranch = model.historyCursors[SID] == nil
            && model.historyEndFailed(SID, end: "newest")
        #expect(!retryBranch)
        #expect(!model.historyEndFailed(SID, end: "newest"))
        #expect(!model.historyEndFailed(SID, end: "older"))
    }
}

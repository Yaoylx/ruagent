import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// iphone-loading-design §3 目录惰性读取验收：目录只读打开的项目；
/// 未打开项目的未决记录仍显示徽标；撤权清理与新建导航不依赖全量预读。

@Suite("lazy catalog (§3)")
@MainActor
struct LazyCatalogTests {

    /// Two projects on every minted connection: the fixture one plus a
    /// second one the test never opens.
    private func twoProjectRoutes() -> (String, JSONValue?) -> JSONValue? {
        { method, params in
            if method == "project/list" {
                if case var .array(items) = (try? fixtureJSON("project-list.json")) ?? .array([]) {
                    items.append(.object([
                        "key": .string("unopened-proj"),
                        "displayName": .string("未打开"),
                        "sessionCount": .number(3),
                        "lastUpdated": .string("2026-11-01"),
                    ]))
                    return .array(items)
                }
            }
            if method == "session/window",
               params?["projectKey"]?.string == "unopened-proj" {
                return .object([
                    "ids": .array([.string("11111111-2222-3333-4444-555555555555")]),
                    "rows": .array([.object([
                        "id": .string("11111111-2222-3333-4444-555555555555"),
                        "model": .string("local/first"),
                        "owner": .object(["kind": .string("thisServer")]),
                        "status": .string("active"),
                        "tags": .array([]),
                        "title": .string("未打开项目的会话"),
                        "updatedAt": .string("2026-11-01"),
                    ])]),
                ])
            }
            return fixtureRoutes()(method, params)
        }
    }

    /// Connect + catalog: the unopened project's `session/list` is
    /// NEVER requested; opening the fixture project reads exactly its
    /// own list, and a catalog refresh afterwards reads only the
    /// opened project's.
    @Test func catalogReadsOnlyOpenedProjects() async throws {
        let harness = makeHarness()
        harness.factory.route = twoProjectRoutes()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog verified", harness.model.$grantedProjects) {
            $0.count == 2
        }
        // Give the catalog pass its chance to (wrongly) read the
        // unopened project: the pass itself completes when the OPENED
        // set's reads are done — there are none yet, so the only honest
        // evidence is that zero session/list requests exist at all.
        #expect(harness.log.count(of: "session/window") == 0,
                "no project is opened — nothing may be pre-read")

        // Opening the fixture project reads exactly one list: its own.
        await harness.model.openProject(PK)
        await expectPublished("opened project listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let fixtureListReads = harness.log.snapshot().filter {
            $0.method == "session/window" && $0.stage == "sent"
        }
        #expect(fixtureListReads.count == 1, "exactly the opened project's read")
        #expect(harness.model.sessions["unopened-proj"] == nil,
                "the unopened project stays unread")

        // A catalog refresh re-reads the project ONLY while its list
        // screen is visible (§3 可见生命周期) — and still never the
        // unopened one. Hidden/not-visible projects keep their cached
        // list without any read.
        await harness.model.setProjectVisible(PK, true)
        harness.factory.connection(0).emit(catalogChanged())
        await harness.log.awaitCount(of: "session/window", reaching: 2)
        #expect(harness.log.count(of: "session/window") == 2)
        #expect(harness.model.sessions["unopened-proj"] == nil)
        // Hiding ends the lifecycle: the next pass reads nothing.
        await harness.model.setProjectVisible(PK, false)
        harness.factory.connection(0).emit(catalogChanged())
        let extra = await harness.log.awaitCount(of: "session/window", reaching: 3, timeout: 1)
        #expect(!extra, "a hidden project's list is never re-read")
    }

    /// A pending op recorded against a session of the UNOPENED project
    /// still surfaces: the project-level badge set covers it without a
    /// single session/list read of that project.
    @Test func unloadedProjectPendingBadgeSurvives() async throws {
        // Pre-seed a REAL temporary DraftStore BEFORE the model is
        // constructed — cold-start enumeration: the record exists in
        // storage exactly as a killed-mid-flight send would have left
        // it, and the model's own enumeration path is what must find
        // it (never a model-side test hook, never the session list).
        let key = DraftKey(serverHost: "m.ts.net", deviceId: "dev-test",
                           projectKey: "unopened-proj",
                           sessionId: "11111111-2222-3333-4444-555555555555")
        let suite = "ruagent.test.\(UUID().uuidString).coldseed"
        DraftStore(suite: suite).markPending(key, PendingOp(kind: .turnStart, text: "test op"))
        let harness = makeHarness(draftSuite: suite)
        harness.factory.route = twoProjectRoutes()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog verified", harness.model.$grantedProjects) {
            $0.count == 2
        }
        // The catalog pass finishing (project/list replied) is the
        // causal point after which the enumeration ran.
        await expectPublished("badge appears without any list read",
                              harness.model.$unknownProjects) {
            $0.contains("unopened-proj")
        }
        #expect(harness.model.unknownBySession["11111111-2222-3333-4444-555555555555"]?.isEmpty == false,
                "the per-session record surfaces too")
        #expect(harness.model.sessions["unopened-proj"] == nil,
                "…all without ever reading the unopened project's sessions")
        #expect(harness.log.count(of: "session/window") == 0)
    }

    /// Revocation of the unopened project clears the badge and the
    /// store scope — the proof paths never needed the session list.
    @Test func revocationClearsUnloadedProjectState() async throws {
        // Same cold-start seeding as the badge test above.
        let key = DraftKey(serverHost: "m.ts.net", deviceId: "dev-test",
                           projectKey: "unopened-proj",
                           sessionId: "11111111-2222-3333-4444-555555555555")
        let suite = "ruagent.test.\(UUID().uuidString).coldseed"
        DraftStore(suite: suite).markPending(key, PendingOp(kind: .turnStart, text: "test op"))
        let harness = makeHarness(draftSuite: suite)
        harness.factory.route = twoProjectRoutes()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog verified", harness.model.$grantedProjects) {
            $0.count == 2
        }
        await expectPublished("badge present", harness.model.$unknownProjects) {
            $0.contains("unopened-proj")
        }
        // The next project/list drops the project — revocation.
        let conn = harness.factory.connection(0)
        let original = conn.route
        conn.route = { method, params in
            if method == "project/list" {
                return try? fixtureJSON("project-list.json") // fixture only
            }
            return original(method, params)
        }
        conn.emit(catalogChanged())
        await expectPublished("revoked project gone", harness.model.$grantedProjects) {
            $0.count == 1
        }
        await expectPublished("badge cleared", harness.model.$unknownProjects) {
            !$0.contains("unopened-proj")
        }
        #expect(harness.model.unknownBySession["11111111-2222-3333-4444-555555555555"] == nil)
    }

    /// 新建导航: create inside the opened project navigates through the
    /// refreshed list — the create's own catalog refresh re-reads the
    /// opened project, so the exact new id is findable. With the lazy
    /// catalog the read set is the opened projects, which INCLUDES the
    /// project the user is creating in (they are inside it).
    @Test func createdSessionNavigatesThroughOpenedProjectRefresh() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("opened project listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        await harness.model.setProjectVisible(PK, true)

        let windowsBefore = harness.log.count(of: "session/window")
        let listsBefore = harness.log.count(of: "session/list")
        let confirmation = await harness.model.createSession(projectKey: PK, prompt: "新会话首条")
        let createdId = try #require(confirmation?.sessionId)

        #expect(confirmation?.summary.id == createdId)
        #expect(harness.model.projectOf[createdId] == PK)
        #expect(harness.log.count(of: "session/window") == windowsBefore,
                "a confirmed create must not issue another id window")
        #expect(harness.log.count(of: "session/list") == listsBefore + 1,
                "a confirmed create re-reads only its exact session row")
        print("confirmed create id=\(createdId); windows \(windowsBefore)->\(harness.log.count(of: "session/window")); lists \(listsBefore)->\(harness.log.count(of: "session/list"))")
    }

    /// 不变的事实不重试终态失败:会话仍被他处持有时(列表证明
    /// owner 不是本机),目录通行既不重试 attach 也不浪费读取;事实
    /// 变化(释放)的正向用例在 §8.3 回归套件里。
    @Test func unchangedOwnedFactsNeverAutoRetry() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("opened project listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        // The ownership fact says HELD BY ANOTHER process — in the
        // list (wire kind `heldByOther` is the remote projection),
        // at the attach endpoint, and consistently in kernel/status:
        // a session this daemon does not host never appears there.
        let conn = harness.factory.connection(0)
        let base = conn.route
        conn.route = { method, params in
            if method == "session/window",
               case var .object(window)? = base(method, params),
               case var .array(rows)? = window["rows"],
               case var .object(first)? = rows.first {
                first["owner"] = .object(["kind": .string("heldByOther")])
                rows[0] = .object(first)
                window["rows"] = .array(rows)
                return .object(window)
            }
            if method == "kernel/status" { return .array([]) }
            return base(method, params)
        }
        conn.errorRoute = { method, _ in
            method == "session/attach"
                ? rpcError(message: "owned", dataCode: "SESSION_OWNED") : nil
        }
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("terminal owned state", harness.model.$sessionErrors) {
            $0[SID]?.kind == .ownedByOtherProcess
        }
        let attachBaseline = harness.log.count(of: "session/attach")
        conn.errorRoute = { _, _ in nil }
        conn.emit(catalogChanged())
        // The re-arm fact read runs (the demand exists) but the facts
        // still say owned — NO new attach may fire.
        let extra = await harness.log.awaitCount(of: "session/attach", reaching: attachBaseline + 1, timeout: 1)
        #expect(!extra, "unchanged ownership facts never re-arm a terminal failure")
    }
}


// MARK: §8.3 catalog regressions — entry-once lifecycle, trailing
// invalidation, per-project tokens, re-arm facts, create direct
// navigation, revocation boundaries.

@Suite("catalog §8.3 regressions")
@MainActor
struct CatalogRegressions {

    /// 目录进入只一次:冷进列表屏幕(setProjectVisible + openProject)
    /// 恰好一次 session/list。
    @Test func listScreenColdEntryCostsExactlyOneRead() async {
        let (model, _, _, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        await model.openProject(PK)
        #expect(log.count(of: "session/window") == 1)
    }

    /// 离开不再投入:entry 读挂起时屏幕结束(cancel + hide)——释放后
    /// 不回填缓存、不发出 config、不重发第二份 list。
    @Test func leavingDuringScreenTaskInvestsNothingFurther() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        let conn = factory.connection(0)
        conn.gate("session/window")
        let cursor = log.cursor()
        let screen = Task {
            await model.setProjectVisible(PK, true)
            await model.openProject(PK)
            await model.loadProjectConfig(PK)
        }
        let parked = await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/window" && $0.stage == "parked"
        }
        screen.cancel()
        await model.setProjectVisible(PK, false)
        conn.ungate("session/window")
        await screen.value
        try #require(parked != nil)
        #expect(log.count(of: "session/window") == 1)
        #expect(model.sessions[PK] == nil)
        #expect(log.count(of: "project/config") == 0,
                "the cancelled screen never invests the config read")
    }

    /// 关闭列表后刷新不再读(隐藏的项目没有读取需求)。
    @Test func closedListNoLongerRefreshes() async throws {
        let (model, _, _, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.openProject(PK)
        let count = log.count(of: "session/window")
        await model.refreshCatalog()
        #expect(log.count(of: "session/window") == count,
                "back to project root then refresh: \(count) -> \(log.count(of: "session/window"))")
    }

    /// 在途变化尾随:可见项目的 entry 读挂起时 catalog 失效到达 —
    /// 在途回包落地后恰好尾随一次重读,旧数据不成为最终态。
    @Test func inFlightChangeTailsExactlyOnce() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.openProject(PK)
        // The re-entry after an explicit hide is what revalidates:
        // paint-first cache, one fresh read behind it.
        await model.setProjectVisible(PK, false)
        await model.setProjectVisible(PK, true)
        let connection = factory.connection(0)
        let base = connection.route
        let answered = UnsafeBox(false)
        connection.route = { method, params in
            if method == "session/window" {
                if answered.value {
                    return .object(["ids": .array([]), "rows": .array([])])
                }
                answered.set(true)
            }
            return base(method, params)
        }
        let count = log.count(of: "session/window")
        connection.gate("session/window")
        let cursor = log.cursor()
        let open = Task { await model.openProject(PK) }
        let parked = await log.nextBounded(after: cursor, timeout: 5) {
            $0.method == "session/window" && $0.stage == "parked"
        }
        await model.refreshCatalog()
        connection.ungate("session/window")
        await open.value
        try #require(parked != nil && answered.value)
        // Model-published truth first: the trailing read's empty list
        // landing IS the causal completion point — only then does the
        // request count mean anything (never assert counts off raw
        // request events that precede the apply).
        let landed = await awaitPublished("authoritative trailing list", model.$sessions, deadlineNs: 2_000_000_000) {
            $0[PK]?.isEmpty == true
        }
        #expect(landed, "the trailing read's truth is what lands")
        #expect(log.count(of: "session/window") == count + 2,
                "the invalidation tails the in-flight read exactly once")
    }

    /// 未验权打开保持可见:验权挂起时打开的列表在核验后读到,之后的
    /// 刷新还会再读(可见标志存活),且只按需求量读。
    @Test func openingWhileVerifyingContinuesToBeVisible() async throws {
        let (model, _, factory, log) = makeHarness()
        factory.onMint = { $0.gate("project/list") }
        let cursor = log.cursor()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        let connection = factory.connection(0)
        let parked = await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "project/list" && $0.stage == "parked"
        }
        await model.setProjectVisible(PK, true)
        await model.openProject(PK)
        connection.ungate("project/list")
        await expectPublished("entry list", model.$sessions) { $0[PK] != nil }
        try #require(parked != nil)
        let count = log.count(of: "session/window")
        await model.refreshCatalog()
        #expect(model.visibleProjects.contains(PK))
        #expect(log.count(of: "session/window") > count)
    }

    /// 旧连接的回包不能清替代连接的槽位:同项目换连接后,旧连接的
    /// 迟到释放绝不抵消新连接的在途读,也没有第三次重复读。
    @Test func oldConnectionCannotClearReplacementSlot() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        let first = factory.connection(0)
        first.gate("session/window")
        let cursor = log.cursor()
        let old = Task { await model.openProject(PK) }
        let firstParked = await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/window" && $0.stage == "parked"
        }
        factory.onMint = { $0.gate("session/window") }
        let nextCursor = log.cursor()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        let newer = factory.connection(1)
        let secondParked = await log.nextBounded(after: nextCursor, timeout: 2) {
            $0.connectionOrdinal == newer.ordinal && $0.method == "session/window"
                && $0.stage == "parked"
        }
        first.ungate("session/window")
        await old.value
        let another = Task { await model.openProject(PK) }
        let duplicate = await log.awaitCount(of: "session/window", reaching: 3, timeout: 0.3)
        newer.ungate("session/window")
        await another.value
        try #require(firstParked != nil && secondParked != nil)
        #expect(!duplicate)
    }

    /// 释放他处占用的会话可以重武装 — 不打开列表、不靠永久可见:
    /// 目录通行承担该项目的再武装事实读,owner 回到本机即恢复 attach。
    @Test func releasedOwnedSessionReArmsWithoutOpeningList() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)
        let summary = try #require(model.sessions[PK]?.first)
        await model.setProjectVisible(PK, false)
        let connection = factory.connection(0)
        connection.errorRoute = { method, _ in
            method == "session/attach"
                ? rpcError(message: "owned elsewhere", dataCode: "SESSION_OWNED") : nil
        }
        await model.view(session: summary, projectKey: PK)
        await expectPublished("owned elsewhere", model.$sessionErrors) {
            $0[SID]?.kind == .ownedByOtherProcess
        }
        // While the other process holds it, kernel/status honestly
        // omits the session (this daemon does not host it).
        let connection0 = connection
        let base = connection0.route
        let owned = UnsafeBox(true)
        connection0.route = { method, params in
            if method == "kernel/status", owned.value { return .array([]) }
            return base(method, params)
        }
        let baseline = log.count(of: "session/attach")
        connection.errorRoute = { _, _ in nil }
        owned.set(false)
        await model.refreshCatalog()
        let attached = await log.awaitCount(of: "session/attach", reaching: baseline + 1, timeout: 2)
        #expect(attached, "the released session re-attaches through the kernel/status hosting fact")
    }

    /// 创建确认直达不被目录卡住:kernel/status 挂起时确认的创建立即
    /// 返回并立即可导航,即使下一趟列表为空该行也不丢。
    @Test func confirmedCreateNotHeldByUnrelatedRpc() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.setProjectVisible(PK, true)

        let conn = factory.connection(0)
        let original = conn.route
        conn.route = { method, params in
            method == "session/window"
                ? .object(["ids": .array([]), "rows": .array([])])
                : original(method, params)
        }
        conn.gate("kernel/status")

        let cursor = log.cursor()
        let unrelatedRefresh = Task { await model.refreshCatalog() }
        let parked = try #require(await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "kernel/status" && $0.stage == "parked"
        })
        #expect(parked.stage == "parked")

        let windowsBefore = log.count(of: "session/window")
        let listsBefore = log.count(of: "session/list")
        let confirmation = await model.createSession(projectKey: PK, prompt: "confirmed")
        let createdId = try #require(confirmation?.sessionId)

        let authoritativeRow = try #require(try fixtureJSON("session-list.json").array?.first)
        let authoritative = try SessionWindowRig.expectedSummary(authoritativeRow)
        #expect(confirmation?.summary == authoritative)
        #expect(confirmation?.summary.id == createdId)
        #expect(model.projectOf[createdId] == PK)
        #expect(log.count(of: "session/window") == windowsBefore,
                "confirmation is independent of the parked catalog window")
        #expect(log.count(of: "session/list") == listsBefore + 1,
                "confirmation performs only the targeted row read")
        print("unrelated kernel/status parked; confirmed id=\(createdId); window count=\(log.count(of: "session/window")); list count=\(log.count(of: "session/list"))")

        conn.ungate("kernel/status")
        await unrelatedRefresh.value
    }

    /// 同连接撤权再授权不接受旧 create/config:撤权边界后落地的旧
    /// 回包不恢复引擎、列表或配置(客户端项目 token 契约)。
    @Test func regrantDoesNotAcceptOldCreateOrConfig() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        let conn = factory.connection(0)
        let base = conn.route
        conn.gate("session/create")
        conn.gate("project/config")
        let cursor = log.cursor()
        let create = Task { await model.createSession(projectKey: PK, prompt: "old scope") }
        let config = Task { await model.loadProjectConfig(PK) }
        let parkedCreate = await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/create" && $0.stage == "parked"
        }
        let parkedConfig = await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "project/config" && $0.stage == "parked"
        }
        conn.route = { method, params in
            method == "project/list" ? .array([]) : base(method, params)
        }
        await model.refreshCatalog()
        let wasRevoked = !model.grantVerified.contains(PK)
        conn.route = base
        await model.refreshCatalog()
        conn.ungate()
        let result = await create.value
        await config.value
        try #require(parkedCreate != nil && parkedConfig != nil
                     && wasRevoked && model.grantVerified.contains(PK))
        #expect(result == nil)
        #expect(model.sessions[PK] == nil)
        #expect(model.engines[SID] == nil)
        #expect(model.projectModels[PK] == nil)
    }

    /// 重连的打开读在新连接上存活:entry 读挂在旧连接时重连,替代
    /// 连接的目录通行重发它并回填列表(§8.3 重连可见项目仍能重发)。
    @Test func reconnectedOpenProjectReadSurvivesOldFlight() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        let old = factory.connection(0)
        let cursor = log.cursor()
        old.gate("session/window")
        let read = Task { await model.openProject(PK) }
        let parked = await log.nextBounded(after: cursor, timeout: 5) {
            $0.method == "session/window" && $0.stage == "parked"
        }
        guard parked != nil else {
            old.drop(); await read.value
            Issue.record("entry not parked"); return
        }
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        old.ungate("session/window")
        await read.value
        #expect(factory.connection(1).sentMethods().contains("session/window"),
                "replacement read list? \(factory.connection(1).sentMethods())")
        #expect(model.sessions[PK] != nil, "opened project remained empty")
    }

    /// 冷撤权清草稿、未决徽标只认当前授权集(审计回归迁移)。
    @Test func coldUnopenedPendingAndRevokedDraft() async throws {
        let suite = "audit.\(UUID().uuidString)"
        let drafts = DraftStore(suite: suite)
        let granted = DraftKey(serverHost: "m.ts.net", deviceId: "dev-test",
                               projectKey: PK, sessionId: SID)
        let revoked = DraftKey(serverHost: "m.ts.net", deviceId: "dev-test",
                               projectKey: String(repeating: "a", count: 64), sessionId: "old")
        let op = drafts.markPending(granted, PendingOp(kind: .turnStart, text: "cold"))
        drafts.markPending(revoked, PendingOp(kind: .turnStart, text: "revoked offline"))
        let store = MemorySecretStore()
        let factory = ConnectionFactory()
        try store.save("token.m.ts.net.dev-test", value: "tok")
        let model = AppModel(store: store, draftSuite: suite,
            userDefaults: UserDefaults(suiteName: suite + ".settings")!,
            connectionFactory: { try factory.make($0) })
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        #expect(model.unknownProjects == [PK])
        #expect(model.unknownBySession[SID]?.first?.id == op.id)
        #expect(factory.log.count(of: "session/window") == 0)
        let original = factory.connection(0).route
        factory.connection(0).route = { method, params in
            if method == "project/list", case var .array(items)? = original(method, params) {
                items.append(.object([
                    "key": .string(revoked.projectKey), "displayName": .string("again"),
                    "sessionCount": .number(1), "lastUpdated": .string("")]))
                return .array(items)
            }
            return original(method, params)
        }
        await model.refreshCatalog()
        try #require(model.grantVerified.contains(revoked.projectKey))
        #expect(drafts.load(revoked) == nil, "old pending still on disk")
        #expect(!model.unknownProjects.contains(revoked.projectKey),
                "old pending resurfaced after regrant")
    }
}

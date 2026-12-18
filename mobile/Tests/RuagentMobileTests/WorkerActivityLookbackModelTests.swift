import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// iphone-loading-remaining-20261208 §4 model-level verification:
/// explicit-intent-only requesting, single-flight, before sequencing,
/// tail catch-up paging, determinate-error honesty, INVALID_PARAMS
/// fresh-tail retry, occlusion/disconnection invalidation and state
/// clearing — all driven through the REAL AppModel + scripted
/// in-memory connection. The fake server emulates the derived-file
/// paginator byte-honestly (backward by byte budget over real-shaped
/// fragment lines). Every wait is on published state or the shared
/// event log — never a sleep, never mutual waiting.

// MARK: byte-exact fixture emulation (same shapes as the pure-data suite)

private func lbFragLine(o: UInt64, u: UInt64, k: String,
                        i: UInt64 = 0, n: UInt64 = 1, d: String) -> String {
    let encoded = (try? JSONValue.string(d).serialized()) ?? "\"\""
    return "{\"o\":\(o),\"u\":\(u),\"k\":\"\(k)\",\"i\":\(i),\"n\":\(n),\"d\":\(encoded)}\n"
}

private func lbToolContent(id: String, title: String, status: String) -> String {
    let encodedId = (try? JSONValue.string(id).serialized()) ?? "\"\""
    let encodedTitle = (try? JSONValue.string(title).serialized()) ?? "\"\""
    let encodedStatus = (try? JSONValue.string(status).serialized()) ?? "\"\""
    return "{\"id\":\(encodedId),\"title\":\(encodedTitle),\"status\":\(encodedStatus),\"readOnly\":true}"
}

/// An append-only derived generation with byte positions and the
/// server's backward byte-budget paginator. `pageBytes` lets a test
/// model tiny budgets without violating the server's own min/max —
/// the server NEVER ships a non-final empty page, which is the only
/// client-visible contract the chain logic consumes.
private struct LbDoc {
    private(set) var raws: [String] = []
    private(set) var positions: [UInt64] = []
    private(set) var end: UInt64 = 0

    mutating func append(_ raw: String) {
        positions.append(end)
        raws.append(raw)
        end += UInt64(raw.utf8.count)
    }

    func page(before: UInt64?, upTo knownEnd: UInt64, maxBytes: UInt64)
        -> (lines: [Wire.WorkerActivityLine], b: UInt64, e: UInt64) {
        let e = before ?? knownEnd
        var collected: [(pos: UInt64, raw: String)] = []
        var total: UInt64 = 0
        var index = positions.count - 1
        while index >= 0 {
            let pos = positions[index]
            defer { index -= 1 }
            guard pos < e else { continue }
            let raw = raws[index]
            let length = UInt64(raw.utf8.count)
            if total + length > maxBytes { break }
            total += length
            collected.insert((pos, raw), at: 0)
            if pos == 0 { break }
        }
        let b = collected.first?.pos ?? e
        return (collected.map { Wire.WorkerActivityLine(position: $0.pos, raw: $0.raw) }, b, e)
    }

    /// A wire-shaped result JSON for this document's page, with the
    /// end/facts of the server's answer at this moment.
    func resultJSON(before: UInt64?, upTo knownEnd: UInt64,
                    maxBytes: UInt64, derived: String,
                    readThrough: UInt64, complete: Bool) -> JSONValue {
        let page = page(before: before, upTo: knownEnd, maxBytes: maxBytes)
        let lineObjects: [JSONValue] = page.lines.map { line in
            .object([
                "position": .number(Double(line.position)),
                "raw": .string(line.raw),
            ])
        }
        return .object([
            "lines": .array(lineObjects),
            "b": .number(Double(page.b)),
            "e": .number(Double(page.e)),
            "end": .number(Double(knownEnd)),
            "derived": .string(derived),
            "readThrough": .number(Double(readThrough)),
            "complete": .bool(complete),
            "sourceMissing": .bool(false),
            "neverStarted": .bool(false),
            "sourceLen": .number(Double(knownEnd)),
            "trailingPartial": .bool(false),
            "eventsTruncated": .bool(false),
        ])
    }
}

@Suite("worker activity lookback over the real AppModel path")
@MainActor
struct WorkerActivityLookbackModelTests {

    private func boot(
        _ harness: (model: AppModel, store: MemorySecretStore,
                    factory: ConnectionFactory, log: EventLog)
    ) async {
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("engine installed", harness.model.$engines) { $0[SID] != nil }
        // 活动页独立曝光 (复审必修 5): 回看请求只在曝光期间派发 ——
        // 测试驱动真实页生命周期时按 onAppear/scenePhase 的规则报告。
        harness.model.workerActivityPageAppeared(sessionId: SID, taskId: "t-1")
    }

    /// Count of worker/activity dispatches on the first connection.
    private func activityRequests(_ harness: (model: AppModel, store: MemorySecretStore,
                                              factory: ConnectionFactory, log: EventLog)) -> Int {
        let ordinal = harness.factory.connection(0).ordinal
        return harness.log.snapshot().filter {
            $0.connectionOrdinal == ordinal && $0.method == "worker/activity" && $0.stage == "sent"
        }.count
    }

    /// Uniform-length ASCII line content: at the small paging budgets
    /// the multi-page tests use, equal-length lines yield EXACTLY one
    /// line per page — pages never empty, always advancing, exactly
    /// like the real paginator whose minimum budget fits the maximum
    /// line. (Fragmentation and CJK fidelity are pure-suite concerns;
    /// the model tests drive request sequencing.)
    private func padded(_ base: String) -> String {
        base.count >= 60 ? base : base + String(repeating: "x", count: 60 - base.count)
    }

    /// Wire a scripted derived-file server into the harness: the doc,
    /// its served end, and the per-request `before` log all live in
    /// boxes the test owns — inputs, never timing.
    /// errorRoute of the fake connection runs BEFORE the route for
    /// every dispatch — the recording hook lives there so a FAILED
    /// request still discloses the `before` it carried (the server
    /// received it; the read is what failed). Tests inject scripted
    /// errors through `errors`, never by replacing the closure chain.
    private func wireActivityServer(
        _ harness: (model: AppModel, store: MemorySecretStore,
                    factory: ConnectionFactory, log: EventLog),
        doc: UnsafeBox<LbDoc>,
        servedEnd: UnsafeBox<UInt64>,
        derived: UnsafeBox<String>,
        readThrough: UnsafeBox<UInt64>,
        complete: UnsafeBox<Bool>,
        pageBytes: UInt64,
        befores: UnsafeBox<[UInt64?]>,
        errors: UnsafeBox<((String, JSONValue?) -> KernelError?)?> = UnsafeBox(nil)
    ) {
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.errorRoute = { method, params in
                if method == "worker/activity" {
                    var before: UInt64?
                    if let value = params?["before"]?.number {
                        before = UInt64(value)
                    }
                    // UnsafeBox values are structs: read-modify-write,
                    // never mutate the copy.
                    var recorded = befores.value
                    recorded.append(before)
                    befores.set(recorded)
                }
                return errors.value?(method, params)
            }
            conn.route = { method, params in
                guard method == "worker/activity" else { return original(method, params) }
                var before: UInt64?
                if let value = params?["before"]?.number {
                    before = UInt64(value)
                }
                return doc.value.resultJSON(
                    before: before, upTo: servedEnd.value,
                    maxBytes: pageBytes, derived: derived.value,
                    readThrough: readThrough.value, complete: complete.value)
            }
        }
    }

    /// 首次进入/布局/页切换 0 请求: opening the fullscreen detail and
    /// switching tabs (activity included) never touches worker/activity;
    /// even a disappearing page fires nothing.
    @Test func enteringAndTabSwitchingFireZeroActivityRequests() async throws {
        let harness = makeHarness()
        let doc = UnsafeBox(LbDoc())
        wireActivityServer(harness, doc: doc, servedEnd: UnsafeBox(0),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(false), pageBytes: 65_536,
                           befores: UnsafeBox([]))
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1",
                                             statusHint: "running")
        await expectPublished("detail read resolves", harness.model.$workerDetails) {
            $0[SID]?["t-1"]?.loading == false
        }
        // Tab switches — activity included — are pure local state.
        harness.model.selectWorkerTab(sessionId: SID, taskId: "t-1", tab: .activity)
        harness.model.selectWorkerTab(sessionId: SID, taskId: "t-1", tab: .delegation)
        harness.model.selectWorkerTab(sessionId: SID, taskId: "t-1", tab: .activity)
        harness.model.workerActivityPageDisappeared(sessionId: SID, taskId: "t-1")
        // 同名推送事件不是 RPC(8 日方案共同约束: 数请求时区分
        // `worker/activity` RPC 和同名推送事件): 推送照常处理,
        // 请求计数不受影响。
        let conn = harness.factory.connection(0)
        conn.emit(.sessionEvent(sessionEvent("worker/activity", seq: 9,
            payload: "\"taskId\":\"t-1\",\"text\":\"runtime notice\"")))
        #expect(activityRequests(harness) == 0,
                "进入/页切换/布局变化 0 次 worker/activity —— 同名推送不计")
    }

    /// 明确意图: 第一次省略 before; 已有区间后 before == lo; lo == 0
    /// 后再向旧 0 次。
    @Test func explicitBackwardIntentSequencesBefore() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: "最早的一条"))
        initial.append(lbFragLine(o: 1, u: 0, k: "text", d: "第二条"))
        let doc = UnsafeBox(initial)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: UnsafeBox(initial.end),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(true), pageBytes: 65_536,
                           befores: befores)
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1",
                                             statusHint: "running")

        // 第一次明确意图: 省略 before, 一页读满 [0, end)。
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("first page merged", harness.model.$workerLookbacks) {
            let state = $0[SID]?["t-1"]
            return state?.merger.lo == 0 && state?.inFlight == nil
                && (state?.entries.count ?? 0) == 2
        }
        #expect(befores.value.count == 1)
        #expect(befores.value[0] == nil, "未读过的第一次请求省略 before")

        // 已读到开头: 再向旧 0 次。
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        #expect(befores.value.count == 1, "lo == 0 后向旧上翻 0 次请求")

        // 投影内容按位置/序号: 两条文本都在, 不与实时快照混排。
        let state = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(state?.entries.count == 2)
        if case let .text(first) = state?.entries.first?.content {
            #expect(first == "最早的一条")
        } else {
            Issue.record("expected the first text entry")
        }
    }

    /// 已有区间但未到开头: before == 当前 lo, 向旧逐页。
    @Test func backwardBeforeFollowsCurrentLo() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        for index in 0..<4 {
            initial.append(lbFragLine(o: UInt64(index), u: 0, k: "text",
                                      d: padded("line-\(index)")))
        }
        let doc = UnsafeBox(initial)
        let befores = UnsafeBox<[UInt64?]>([])
        // 小预算: 一页一行 —— 服务器形状合法(非末尾页非空), 客户端
        // 逐页链接逻辑被真实驱动。
        wireActivityServer(harness, doc: doc, servedEnd: UnsafeBox(initial.end),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(false), pageBytes: 150,
                           befores: befores)
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1",
                                             statusHint: "running")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("tail page merged", harness.model.$workerLookbacks) {
            let state = $0[SID]?["t-1"]
            return state?.merger.lo == initial.positions[3] && state?.inFlight == nil
        }
        #expect(befores.value.count == 1)
        #expect(befores.value[0] == nil)

        // 再一次向旧: before == 当前 lo。
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("second page merged", harness.model.$workerLookbacks) {
            let state = $0[SID]?["t-1"]
            return state?.merger.lo == initial.positions[2] && state?.inFlight == nil
        }
        #expect(befores.value.count == 2)
        #expect(befores.value[1] == initial.positions[3],
                "已有区间后向旧请求 before == lo")
        let state = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(state?.entries.count == 2, "尾部两条在区间内")
        #expect(state?.merger.hi == initial.end)
    }

    /// 单飞: 在途时再点 0 次; 回包落地后才允许下一发。
    @Test func singleFlightBlocksOverlapWhileInFlight() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: "甲"))
        initial.append(lbFragLine(o: 1, u: 0, k: "text", d: "乙"))
        let doc = UnsafeBox(initial)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: UnsafeBox(initial.end),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(true), pageBytes: 65_536,
                           befores: befores)
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.gate("worker/activity")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "worker/activity" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/activity")
            Issue.record("worker/activity never parked")
            return
        }
        // 在途: 再点三次都是 0 次 —— 单飞的证据是日志里恰有一次派发。
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        #expect(activityRequests(harness) == 1,
                "在途期间的点击 0 次新请求(恰一次派发)")
        conn.ungate("worker/activity")
        await expectPublished("in flight lands", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.inFlight == nil && $0[SID]?["t-1"]?.entries.count == 2
        }
        #expect(activityRequests(harness) == 1)
        #expect(befores.value.count == 1)
    }

    /// 尾补: end 大于 hi 时自动从 end 往前逐页取到 b ≤ hi 为止,
    /// before 链式递减, 区间不重不漏。
    @Test func tailCatchUpPagesBackUntilContiguous() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("first")))
        let doc = UnsafeBox(initial)
        let servedEnd = UnsafeBox(initial.end)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: servedEnd,
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(false), pageBytes: 150,
                           befores: befores)
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1",
                                             statusHint: "running")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("first read", harness.model.$workerLookbacks) {
            let state = $0[SID]?["t-1"]
            return state?.merger.lo == 0 && state?.inFlight == nil
        }
        #expect(befores.value.count == 1, "首次页 b == 0, end == hi, 不续发")

        // 文件增长三行, 用户点「检查新写入的活动」(lo == 0 且
        // !complete → 提供): 尾页 end > hi, 逐页尾补到相接。
        var grown = doc.value
        grown.append(lbFragLine(o: 1, u: 0, k: "text", d: padded("new-one")))
        grown.append(lbFragLine(o: 2, u: 0, k: "text", d: padded("new-two")))
        grown.append(lbFragLine(o: 3, u: 0, k: "text", d: padded("new-three")))
        doc.set(grown)
        servedEnd.set(grown.end)
        harness.model.userLookbackCheckNewIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("tail catch-up complete", harness.model.$workerLookbacks) {
            let state = $0[SID]?["t-1"]
            return state?.merger.hi == grown.end && state?.inFlight == nil
                && (state?.entries.count ?? 0) == 4
        }
        // before 链: 省略 before → 各续页 b, 直到 b ≤ hi 停止。
        let chain = befores.value
        #expect(chain.count >= 4, "尾补至少跨三行各一页, got \(chain)")
        #expect(chain.count >= 2 && chain[1] == nil, "检查新写入省略 before")
        var seen: [UInt64] = []
        for step in chain.dropFirst(2).compactMap({ $0 }) {
            if let last = seen.last {
                #expect(step < last, "续链 before 严格递减")
            }
            seen.append(step)
        }
        #expect(!seen.isEmpty, "至少一页续链")
        // 区间不重不漏: lo == 0 且铺满。
        let state = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(state?.merger.lo == 0)
        #expect(state?.merger.tilesContinuously() == true, "尾补后区间链式铺满")
        // 内容无重复: 四条序号 0..3 各一条。
        #expect(state?.entries.count == 4)
        if case let .text(last) = state?.entries.last?.content {
            #expect(last == padded("new-three"))
        } else {
            Issue.record("expected the last new text")
        }
        if case let .text(first) = state?.entries.first?.content {
            #expect(first == padded("first"))
        } else {
            Issue.record("expected the original text first")
        }
    }

    /// 确定错误: 保留已读内容, 记录原错误, 不自动重试, 重试按钮出现;
    /// 用户重试才发下一发。
    @Test func determinateErrorKeepsContentAndNeverAutoRetries() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: "已读内容"))
        let doc = UnsafeBox(initial)
        let servedEnd = UnsafeBox(initial.end)
        let befores = UnsafeBox<[UInt64?]>([])
        let errors = UnsafeBox<((String, JSONValue?) -> KernelError?)?>(nil)
        wireActivityServer(harness, doc: doc, servedEnd: servedEnd,
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(false), pageBytes: 65_536,
                           befores: befores, errors: errors)
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1",
                                             statusHint: "running")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("first read", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.entries.count == 1 && $0[SID]?["t-1"]?.inFlight == nil
        }
        #expect(befores.value.count == 1)

        // 让「检查新写入」失败为确定 RPC 错误。
        errors.set({ method, _ in
            method == "worker/activity"
                ? rpcError(message: "backend read failed", dataCode: "KERNEL_ERROR")
                : nil
        })
        harness.model.userLookbackCheckNewIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("determinate error recorded", harness.model.$workerLookbacks) {
            let state = $0[SID]?["t-1"]
            return state?.error != nil && state?.inFlight == nil
        }
        let errored = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(errored?.entries.count == 1, "确定错误保留已读回看内容")
        #expect(errored?.error?.contains("KERNEL_ERROR") == true,
                "原错误被保存 —— 稳定码透传")
        let controls = harness.model.workerLookbackControls(sessionId: SID, taskId: "t-1")
        #expect(controls.canRetry, "按钮变「重试」")
        #expect(!controls.canCheckNew, "出错后不再提供「检查新写入」")
        let countAtError = befores.value.count
        #expect(countAtError == 2)
        // 不自动重试: 再没有任何新请求出现(用户没点)。
        #expect(befores.value.count == countAtError,
                "错误绝不触发自动重试")

        // 用户重试: 错误清除, 新的一发(尾部失败 → 省略 before 的尾部)。
        errors.set(nil)
        harness.model.userLookbackRetryIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("retry dispatched", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.error == nil && $0[SID]?["t-1"]?.inFlight == nil
        }
        #expect(befores.value.count == 3, "用户重试才发出下一发")
        #expect(befores.value[2] == nil, "尾部失败的重试是省略 before 的尾部读")
    }

    /// INVALID_PARAMS: 服务器重建了派生代 —— 旧 before 永远无效。
    /// 重试从新 end 重读(省略 before), 绝不盲目重放同一个 before。
    @Test func invalidParamsRetryRestartsFromFreshTail() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("first")))
        initial.append(lbFragLine(o: 1, u: 0, k: "text", d: padded("second")))
        let doc = UnsafeBox(initial)
        let befores = UnsafeBox<[UInt64?]>([])
        let errors = UnsafeBox<((String, JSONValue?) -> KernelError?)?>(nil)
        wireActivityServer(harness, doc: doc, servedEnd: UnsafeBox(initial.end),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(false), pageBytes: 150,
                           befores: befores, errors: errors)
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1",
                                             statusHint: "running")
        // 读尾页 → 向旧读失败 INVALID_PARAMS。
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("tail merged", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.inFlight == nil && $0[SID]?["t-1"]?.merger.lo == initial.positions[1]
        }
        let loAfterFirst = harness.model.workerLookbacks[SID]?["t-1"]?.merger.lo
        errors.set({ method, _ in
            method == "worker/activity"
                ? rpcError(message: "maxBytes outside [16384, 65536]", dataCode: "INVALID_PARAMS")
                : nil
        })
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("invalid params error", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.error != nil && $0[SID]?["t-1"]?.inFlight == nil
        }
        #expect(befores.value.count == 2)
        #expect(befores.value[1] == loAfterFirst, "失败的那发带着 before == lo")
        #expect(loAfterFirst == initial.positions[1], "uniform lines page exactly one per page")

        // 用户重试: 从新的 end 重读 —— 省略 before, 绝不重放旧 before。
        errors.set(nil)
        harness.model.userLookbackRetryIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("retry lands", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.error == nil && $0[SID]?["t-1"]?.inFlight == nil
        }
        #expect(befores.value.count == 3)
        #expect(befores.value[2] == nil,
                "INVALID_PARAMS 之后的重试省略 before —— 从新 end 重读")
    }

    /// 遮挡/离场作废: 页面消失释放在途位但不算确定错误; 迟到的回包
    /// 永不落地。重开后照常。
    @Test func disappearingPageVoidsInFlightWithoutDeterminateError() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("stale-reply-text")))
        let doc = UnsafeBox(initial)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: UnsafeBox(initial.end),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(true), pageBytes: 65_536,
                           befores: befores)
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.gate("worker/activity")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "worker/activity" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/activity")
            Issue.record("worker/activity never parked")
            return
        }
        // 遮挡/离场: 在途作废。
        harness.model.workerActivityPageDisappeared(sessionId: SID, taskId: "t-1")
        await expectPublished("in-flight voided", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.inFlight == nil
        }
        // 游标先于 ungate —— 旧回包的 replied 条目是落地路径执行
        // 完毕的确定性同步点。旧回包按原夹具内容(stale-reply-text)
        // 计算 —— 与新读的内容完全不同 (复审: 落地内容可区分)。
        let replyCursor = harness.log.cursor()
        conn.ungate("worker/activity")
        guard await harness.log.nextBounded(after: replyCursor, timeout: 5, matching: {
            $0.method == "worker/activity" && $0.stage == "replied"
        }) != nil else {
            Issue.record("the stale reply never completed")
            return
        }
        #expect((harness.model.workerLookbacks[SID]?["t-1"]?.entries ?? []).isEmpty,
                "离场后迟到回包绝不落地 —— 即使它携带合法内容")
        // 旧回包已处理完毕, 服务器内容换成全新文本: 新读落地后,
        // 若内容是新文本 ⇒ 落地的是新读; 若旧回包偷偷落过地, 内容
        // 会带着 stale-reply-text 的字样或重复条目。
        var fresh = LbDoc()
        fresh.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("fresh-reply-text")))
        doc.set(fresh)
        // 重开: 页面重新出现, 曝光恢复 —— 新意图照常。
        harness.model.workerActivityPageAppeared(sessionId: SID, taskId: "t-1")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("fresh read lands", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.entries.count == 1 && $0[SID]?["t-1"]?.inFlight == nil
        }
        let state = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(state?.error == nil, "作废不是确定错误")
        // 落地内容是新文本而非旧文本 —— 迟到的旧回包没有任何痕迹。
        if case let .text(text) = state?.entries.first?.content {
            #expect(text == padded("fresh-reply-text"), "落地的是新读的内容")
            #expect(!text.contains("stale-reply-text"), "旧回包的正文绝不出现")
        } else {
            Issue.record("expected the fresh text entry")
        }
        #expect(state?.entries.count == 1, "迟到回包没有制造重复条目")
    }

    /// 换代经模型路径: 服务器重建派生代(gen-b)后, 晚发请求的响应
    /// 整代替换, 旧内容不残留。
    @Test func generationReplacementThroughTheModelPath() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: "旧代文字"))
        let doc = UnsafeBox(initial)
        let servedEnd = UnsafeBox(initial.end)
        let derived = UnsafeBox("gen-a")
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: servedEnd,
                           derived: derived, readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(false), pageBytes: 65_536,
                           befores: befores)
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1",
                                             statusHint: "running")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("gen-a merged", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.merger.derived == "gen-a" && $0[SID]?["t-1"]?.inFlight == nil
        }
        // 服务器重建: 文件重来(gen-b), 内容完全不同。
        var rebuilt = LbDoc()
        rebuilt.append(lbFragLine(o: 0, u: 0, k: "text", d: "新代文字"))
        doc.set(rebuilt)
        servedEnd.set(rebuilt.end)
        derived.set("gen-b")
        // 用户检查新写入: 响应换代 —— 已存行清空, 区间来自新代。
        harness.model.userLookbackCheckNewIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("gen-b replaces", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.merger.derived == "gen-b" && $0[SID]?["t-1"]?.inFlight == nil
        }
        let state = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(state?.entries.count == 1)
        if case let .text(text) = state?.entries.first?.content {
            #expect(text == "新代文字", "换代后只有新代内容, 旧代不残留")
        } else {
            Issue.record("expected the new generation's text")
        }
    }

    /// 非法派生行是确定数据错误: 整个回看报错, 不显示任何非法投影。
    @Test func projectionViolationErrorsTheWholeLookback() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        // 合法外壳、非法内容: 序号乱序(u == 0 的序号按位置必须严格递增)。
        initial.append(lbFragLine(o: 1, u: 0, k: "text", d: "错序一"))
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: "错序零"))
        let doc = UnsafeBox(initial)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: UnsafeBox(initial.end),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(true), pageBytes: 65_536,
                           befores: befores)
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1",
                                             statusHint: "running")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("violation recorded", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.error != nil && $0[SID]?["t-1"]?.inFlight == nil
        }
        let state = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(state?.entries.isEmpty == true, "不显示任何非法投影")
        #expect(state?.merger.established == false,
                "原子提交: 坏数据连合并机都未建立 —— 没有半截状态")
        #expect(state?.error != nil)
        #expect(state?.failureNeedsFreshTail == true,
                "数据错误的重试从新 end 重读")
        // 出错时不误报「暂无可显示的早期活动」(复审必修 1)。
        let notes = harness.model.workerLookbackNotes(sessionId: SID, taskId: "t-1")
        #expect(!notes.contains(.nothingDisplayable),
                "同 derived 投影报错不输出「暂无可显示」")
        let countAtError = befores.value.count
        #expect(countAtError == 1)
        #expect(befores.value.count == countAtError, "数据错误不自动重试")
    }

    /// 遮挡作废: 表面隐藏释放在途位、不算确定错误; 迟到回包不落地;
    /// 重开后照常。
    @Test func occlusionVoidsInFlightWithoutError() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("stale-occluded-text")))
        let doc = UnsafeBox(initial)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: UnsafeBox(initial.end),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(true), pageBytes: 65_536,
                           befores: befores)
        await boot(harness)
        let conn = harness.factory.connection(0)
        // 回复侧门控 (终审必修 3): 回包在生成后挂起 —— 内容固定为
        // stale-occluded-text, 之后的夹具更换影响不了它。
        conn.gate("reply/worker/activity")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        guard let oldTask = harness.model.workerLookbackInFlightTask(
            sessionId: SID, taskId: "t-1") else {
            conn.ungate("reply/worker/activity")
            Issue.record("no dispatched lookback task to pin")
            return
        }
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "reply/worker/activity" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("reply/worker/activity")
            Issue.record("worker/activity reply never parked")
            return
        }
        // 遮挡: 活动页自己的离场(独立曝光, 不依赖聊天可见性键)。
        harness.model.workerActivityPageDisappeared(sessionId: SID, taskId: "t-1")
        await expectPublished("in-flight voided by occlusion", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.inFlight == nil
        }
        // 放行固定回包并等待旧请求自身的任务真正走完模型处理
        // (终审必修 3): oldTask 完成即旧回包的模型处理终态。
        conn.ungate("reply/worker/activity")
        await oldTask.value
        #expect((harness.model.workerLookbacks[SID]?["t-1"]?.entries ?? []).isEmpty,
                "遮挡后迟到回包彻底走完后仍绝不落地")
        // 服务器换成全新文本: 新读落地后的内容必须与旧回包可区分。
        var fresh = LbDoc()
        fresh.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("fresh-occlusion-text")))
        doc.set(fresh)
        // 重开: 页面重新出现(真实 UI 的 onAppear 报告)。
        harness.model.workerActivityPageAppeared(sessionId: SID, taskId: "t-1")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("post-occlusion read lands", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.entries.count == 1 && $0[SID]?["t-1"]?.inFlight == nil
        }
        let state = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(state?.error == nil, "遮挡作废不是确定错误")
        #expect(state?.entries.count == 1, "重开后照常 —— 恰一次读的内容")
        if case let .text(text) = state?.entries.first?.content {
            #expect(text == padded("fresh-occlusion-text"),
                    "落地的是新读的文本 —— 不是迟到旧回包的")
            #expect(!text.contains("stale-occluded-text"),
                    "旧回包的正文绝不出现")
        } else {
            Issue.record("expected the fresh text entry")
        }
    }

    /// 撤权清除: 项目从目录消失(撤权)后回看状态整体清除, 迟到
    /// 回包不落地; 已读内容不残留。
    @Test func revocationClearsLookbackState() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("revocable")))
        let doc = UnsafeBox(initial)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: UnsafeBox(initial.end),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(true), pageBytes: 65_536,
                           befores: befores)
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1",
                                             statusHint: "running")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("first read merged", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.entries.count == 1 && $0[SID]?["t-1"]?.inFlight == nil
        }
        // 撤权: project/list 不再包含本项目。
        let conn = harness.factory.connection(0)
        let original = conn.route
        conn.route = { method, params in
            if method == "project/list" { return .array([]) }
            return original(method, params)
        }
        conn.emit(catalogChanged())
        await expectPublished("lookback state dropped with the project",
                              harness.model.$workerLookbacks) {
            $0[SID] == nil
        }
        #expect(harness.model.workerLookbacks[SID] == nil,
                "撤权清除全部回看状态 —— 已读内容不残留")
    }

    /// 投影违背保留上一次合法内容 (复审必修 1): 先读下合法的一代,
    /// 随后一页带来写序违背 —— 旧 merger 与 entries 原样保留, 错误
    /// 可见, 修复来源后点「重试」恢复, 绝不卡死在被污染的合并机里。
    @Test func projectionViolationPreservesLastGoodContentAndRetryRecovers() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("good-content")))
        let doc = UnsafeBox(initial)
        let servedEnd = UnsafeBox(initial.end)
        let derived = UnsafeBox("gen-a")
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: servedEnd,
                           derived: derived, readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(false), pageBytes: 65_536,
                           befores: befores)
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1",
                                             statusHint: "running")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("good content landed", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.entries.count == 1 && $0[SID]?["t-1"]?.inFlight == nil
        }

        // 服务器端写出损坏: 追加一段违反写序的内容(u0 序号倒退)。
        var corrupted = doc.value
        corrupted.append(lbFragLine(o: 1, u: 0, k: "text", d: padded("ordinal-one")))
        corrupted.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("illegal-backstep")))
        doc.set(corrupted)
        servedEnd.set(corrupted.end)
        harness.model.userLookbackCheckNewIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("violation recorded with content preserved",
                              harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.error != nil && $0[SID]?["t-1"]?.inFlight == nil
        }
        let errored = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(errored?.entries.count == 1,
                "投影违背保留上一次合法内容")
        if case let .text(text) = errored?.entries.first?.content {
            #expect(text == padded("good-content"), "合法内容逐字保留")
        } else {
            Issue.record("the last good content must survive the violation")
        }
        #expect(errored?.merger.hi == initial.end,
                "坏页不推进 hi —— 原子提交")
        let notes = harness.model.workerLookbackNotes(sessionId: SID, taskId: "t-1")
        #expect(!notes.contains(.nothingDisplayable),
                "出错不误报「暂无可显示」")

        // 服务器修复来源(重写为合法新内容 —— 同代): 用户点重试,
        // 从新 end 尾部重读, 干净内容落地, 错误清除。
        var fixed = LbDoc()
        fixed.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("good-content")))
        fixed.append(lbFragLine(o: 1, u: 0, k: "text", d: padded("ordinal-one")))
        doc.set(fixed)
        servedEnd.set(fixed.end)
        harness.model.userLookbackRetryIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("retry recovers cleanly", harness.model.$workerLookbacks) {
            let state = $0[SID]?["t-1"]
            return state?.error == nil && state?.inFlight == nil
                && (state?.entries.count ?? 0) == 2
        }
        let recovered = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(recovered?.entries.count == 2, "重试后完整投影")
        #expect(recovered?.merger.tilesContinuously() == true)
    }

    /// 坏新代不清空旧代的模型路径 (复审必修 1): gen-a 合法内容已读,
    /// 换代响应(gen-evil)格式非法 —— gen-a 的内容、区间与事实原样
    /// 保留, 错误记录, 旧代绝不蒸发。
    @Test func malformedNewGenerationKeepsTheOldGeneration() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("gen-a-content")))
        let doc = UnsafeBox(initial)
        let servedEnd = UnsafeBox(initial.end)
        let derived = UnsafeBox("gen-a")
        let broken = UnsafeBox(false)
        let befores = UnsafeBox<[UInt64?]>([])
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                guard method == "worker/activity" else { return original(method, params) }
                var before: UInt64?
                if let value = params?["before"]?.number { before = UInt64(value) }
                var recorded = befores.value
                recorded.append(before)
                befores.set(recorded)
                if broken.value {
                    // 坏新代: 行没有换行终止符 —— 格式非法的回包。
                    let badRaw = "{\"o\":0,\"u\":0,\"k\":\"text\",\"i\":0,\"n\":1,\"d\":\"evil\"}"
                    return .object([
                        "lines": .array([.object([
                            "position": .number(0), "raw": .string(badRaw),
                        ])]),
                        "b": .number(0), "e": .number(Double(badRaw.utf8.count)),
                        "end": .number(Double(badRaw.utf8.count)),
                        "derived": .string("gen-evil"),
                        "readThrough": .number(2_000),
                        "complete": .bool(true),
                        "sourceMissing": .bool(false), "neverStarted": .bool(false),
                        "sourceLen": .number(Double(badRaw.utf8.count)),
                        "trailingPartial": .bool(false), "eventsTruncated": .bool(false),
                    ])
                }
                return doc.value.resultJSON(
                    before: before, upTo: servedEnd.value,
                    maxBytes: 65_536, derived: derived.value,
                    readThrough: 1_000, complete: false)
            }
        }
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1",
                                             statusHint: "running")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("gen-a landed", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.entries.count == 1 && $0[SID]?["t-1"]?.inFlight == nil
        }
        // 换代响应格式非法: 坏新代绝不蒸发旧代。
        broken.set(true)
        harness.model.userLookbackCheckNewIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("malformed generation rejected", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.error != nil && $0[SID]?["t-1"]?.inFlight == nil
        }
        let state = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(state?.merger.derived == "gen-a", "坏新代不能换代")
        #expect(state?.entries.count == 1, "旧代内容原样保留")
        if case let .text(text) = state?.entries.first?.content {
            #expect(text == padded("gen-a-content"))
        } else {
            Issue.record("the old generation must survive the evil reply")
        }
        #expect(state?.failureNeedsFreshTail == true)
    }

    /// 撤权后同连接重授权 (复审必修 5): 派发后撤权(目录除名)、再
    /// 授权(目录恢复)都发生在同一连接上 —— 捕获时的授权代已经作
    /// 废, 迟到的回包绝不落地。
    @Test func reGrantedConnectionNeverLandsPreRevocationReplies() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("pre-regrant-text")))
        let doc = UnsafeBox(initial)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: UnsafeBox(initial.end),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(true), pageBytes: 65_536,
                           befores: befores)
        await boot(harness)
        let conn = harness.factory.connection(0)
        // 回复侧门控 (终审必修 3): 回包在**生成之后**挂起 —— 内容
        // 在路由计算时已固定为 pre-regrant-text, 之后无论服务器夹
        // 具如何变化, 这份回包字节永不再变。
        conn.gate("reply/worker/activity")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        guard let oldTask = harness.model.workerLookbackInFlightTask(
            sessionId: SID, taskId: "t-1") else {
            conn.ungate("reply/worker/activity")
            Issue.record("no dispatched lookback task to pin")
            return
        }
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "reply/worker/activity" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("reply/worker/activity")
            Issue.record("worker/activity reply never parked")
            return
        }
        // 撤权: project/list 除名 → dropProject 清理状态并推进授权代。
        let original = conn.route
        let revokedBox = UnsafeBox(true)
        conn.route = { method, params in
            if method == "project/list" {
                return revokedBox.value ? .array([]) : original(method, params)
            }
            return original(method, params)
        }
        conn.emit(catalogChanged())
        await expectPublished("state dropped on revocation", harness.model.$workerLookbacks) {
            $0[SID] == nil
        }
        // 同连接重授权: 目录恢复 —— 授权代是新代, 但迟到的回包属于
        // 撤销前的旧代, 绝不落地。
        revokedBox.set(false)
        conn.emit(catalogChanged())
        await expectPublished("project re-granted", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        // 放行固定回包并**等待旧请求自身的任务真正走完**模型处理
        // (终审必修 3): 不再需要 FIFO 间接推断 —— oldTask 的完成
        // 就是旧回包模型处理的终态。
        conn.ungate("reply/worker/activity")
        await oldTask.value
        #expect(harness.model.workerLookbacks[SID] == nil,
                "撤销前请求的回包彻底走完后, 状态仍然整体缺失 —— 绝不落地")
        #expect(harness.model.workerLookbacks[SID]?["t-1"]?.inFlight == nil,
                "单飞槽为空")
        // 服务器换成全新文本: 新读落地后内容层面绝不出现撤销前字节。
        var postGrant = LbDoc()
        postGrant.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("post-regrant-text")))
        doc.set(postGrant)
        // 重授权后的正常使用: 用户重新打开项目(会话重新入目),
        // 页面重新出现, 新读照常 —— 它是第二发请求。
        await harness.model.openProject(PK)
        let session = harness.model.sessions[PK]?.first
        if let session {
            await harness.model.view(session: session, projectKey: PK)
        }
        harness.model.workerActivityPageAppeared(sessionId: SID, taskId: "t-1")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("fresh post-regrant read", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.inFlight == nil && $0[SID]?["t-1"] != nil
        }
        let state = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(state?.entries.count == 1, "只有重授权后的新读落地")
        if case let .text(text) = state?.entries.first?.content {
            #expect(text == padded("post-regrant-text"),
                    "落地的是新授权代的新文本")
            #expect(!text.contains("pre-regrant-text"),
                    "撤销前的正文绝不出现 —— 旧回包未落地")
        } else {
            Issue.record("expected the post-regrant text entry")
        }
        #expect(befores.value.count == 2, "旧回包被丢弃, 新读是第二发")
    }

    /// 退后台作废 (复审必修 5): 曝光的活动页在 App 退后台时在途作
    /// 废、曝光代推进; 回包不落地, 也绝不续自动尾补 —— 不依赖任何
    /// 聊天键。
    @Test func backgroundingVoidsInFlightAndStopsTailFill() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("first")))
        let doc = UnsafeBox(initial)
        let servedEnd = UnsafeBox(initial.end)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: servedEnd,
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(false), pageBytes: 65_536,
                           befores: befores)
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.gate("worker/activity")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "worker/activity" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/activity")
            Issue.record("worker/activity never parked")
            return
        }
        // 尾部增量准备好: 如果回包落地会触发自动尾补 —— 但退后台
        // 必须杀死整条链。
        var grown = doc.value
        grown.append(lbFragLine(o: 1, u: 0, k: "text", d: padded("tail-growth")))
        doc.set(grown)
        servedEnd.set(grown.end)
        // 退后台: 无条件推进曝光代并作废在途。
        harness.model.sceneBecameInactive()
        await expectPublished("in-flight voided by backgrounding",
                              harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.inFlight == nil
        }
        // 游标先于 ungate 记录 —— 同步点覆盖整个落地路径。
        let replyCursor = harness.log.cursor()
        conn.ungate("worker/activity")
        // 迟到回包: 代际复核丢弃, 没有任何落地 —— 更没有尾补链。
        // 未恢复活跃前, 即使页面重新报告曝光、用户意图到来也拒发
        // (复审 P2-5: 系统活跃门独立于曝光状态)。确定性同步点: 旧
        // 回包的 replied 日志条目到达 ⇒ 落地路径已执行完毕。
        guard await harness.log.nextBounded(after: replyCursor, timeout: 5, matching: {
            $0.method == "worker/activity" && $0.stage == "replied"
        }) != nil else {
            Issue.record("the stale reply never completed")
            return
        }
        harness.model.workerActivityPageAppeared(sessionId: SID, taskId: "t-1")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        // 派发闸门同步求值: 不活跃 ⇒ 在途位永远立不起来, 状态保持
        // 空 entries。sleep 不允许 —— 闸门是同步代码, 立刻可断言。
        #expect(harness.model.workerLookbacks[SID]?["t-1"]?.inFlight == nil,
                "未恢复活跃前页面出现也不派发")
        #expect((harness.model.workerLookbacks[SID]?["t-1"]?.entries ?? []).isEmpty,
                "迟到回包与后台期间的意图都不落地")
        let requestsWhileInactive = befores.value.count
        #expect(requestsWhileInactive == 1, "后台期间 0 次新请求")

        // 恢复活跃: 曝光报告与意图照常 —— 新读落地, 恰新文本。
        harness.model.sceneBecameActive()
        harness.model.workerActivityPageAppeared(sessionId: SID, taskId: "t-1")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("post-foreground read lands", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.entries.count == 2 && $0[SID]?["t-1"]?.inFlight == nil
        }
        let entries = harness.model.workerLookbacks[SID]?["t-1"]?.entries ?? []
        #expect(entries.count == 2, "回前台后照常 —— 恰新读的内容")
    }

    /// 离开会话作废 (复审必修 5): leave(sessionId:) 无条件作废旧在
    /// 途 —— 不依赖聊天可见性键是否存在。
    @Test func leavingTheSessionVoidsInFlight() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("content")))
        let doc = UnsafeBox(initial)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: UnsafeBox(initial.end),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(true), pageBytes: 65_536,
                           befores: befores)
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.gate("worker/activity")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "worker/activity" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/activity")
            Issue.record("worker/activity never parked")
            return
        }
        // 离开会话 —— 聊天可见性键从未建立过, 旧代码会漏掉作废。
        await harness.model.leave(sessionId: SID)
        await expectPublished("in-flight voided by leave", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.inFlight == nil
        }
        conn.ungate("worker/activity")
    }

    /// 超时触发连接恢复 (复审必修 5): 有界读取 timedOut 与
    /// workerRows 一致走 socketDropped —— 连接被拆除, 不静默吞掉,
    /// 也绝不写成确定错误。
    @Test func timeoutTriggersSocketRecoveryNotSilentDrop() async throws {
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("content")))
        let doc = UnsafeBox(initial)
        let befores = UnsafeBox<[UInt64?]>([])
        let errors = UnsafeBox<((String, JSONValue?) -> KernelError?)?>(nil)
        wireActivityServer(harness, doc: doc, servedEnd: UnsafeBox(initial.end),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(true), pageBytes: 65_536,
                           befores: befores, errors: errors)
        await boot(harness)
        let conn = harness.factory.connection(0)
        errors.set({ method, _ in
            method == "worker/activity" ? KernelError.timedOut : nil
        })
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        // socketDropped 同步拆除连接: isAlive 为假即为恢复已触发
        // (界内, 无静默)。在途位由恢复路径释放, 错误不写成确定错误。
        await expectPublished("socket torn down after timeout",
                              harness.model.$workerLookbacks) { _ in !conn.isAlive }
        let state = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(state?.error == nil, "超时不是确定错误 —— 走连接恢复")
    }

    /// 终态尾补被打断后的恢复入口 (复审 P1-1): 已读 `[0, H)`、
    /// complete 先到、补链途中离场作废旧在途 —— 重开后「加载更
    /// 早」与「检查新写入」都不出现, 但「补齐剩余活动」必须出现,
    /// 一键补齐 `[H, end)` 后入口消失。
    @Test func interruptedTerminalTailFillResumesThroughTheGapEntry() async throws {
        let harness = makeHarness()
        // 小预算一页一行: 尾部补链真实跨多页, 补链中断窗口存在。
        var base = LbDoc()
        for index in 0..<5 {
            base.append(lbFragLine(o: UInt64(index), u: 0, k: "text",
                                   d: padded("line-\(index)")))
        }
        let doc = UnsafeBox(base)
        let servedEnd = UnsafeBox(base.end)
        let complete = UnsafeBox(false)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: servedEnd,
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: complete, pageBytes: 150,
                           befores: befores)
        await boot(harness)
        // 首读尾页(最末行, hi == end 无自动尾补), 然后手动向旧翻
        // 到文件头 —— 有限循环, 超限即失败。
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("tail first read", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.inFlight == nil && $0[SID]?["t-1"] != nil
        }
        var reachedHead = false
        for _ in 0..<12 {
            if harness.model.workerLookbacks[SID]?["t-1"]?.merger.lo == 0 {
                reachedHead = true
                break
            }
            harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
            await expectPublished("backward landed", harness.model.$workerLookbacks) {
                $0[SID]?["t-1"]?.inFlight == nil
            }
        }
        #expect(reachedHead, "向旧翻必须有限步内到文件头")
        #expect(harness.model.workerLookbacks[SID]?["t-1"]?.merger.lo == 0)
        #expect(harness.model.workerLookbacks[SID]?["t-1"]?.merger.hi == base.end,
                "场景前提: [0, H) 已读满, H 是旧 end")

        // 服务器追加两行且 complete 翻 true —— 复审场景: 终态先到,
        // 尾部缺口随后才暴露。
        var grown = doc.value
        grown.append(lbFragLine(o: 5, u: 0, k: "text", d: padded("line-5")))
        grown.append(lbFragLine(o: 6, u: 0, k: "text", d: padded("line-6")))
        doc.set(grown)
        servedEnd.set(grown.end)
        complete.set(true)

        // 用户点「检查新写入」(合并机的 complete 仍是 false ⇒ 入口
        // 在)。门控就位: 尾页 park —— 放行后它落地并同步派发补链
        // 第一页, 那页也 park —— 这就是补链途中。
        let conn = harness.factory.connection(0)
        conn.gate("worker/activity")
        harness.model.userLookbackCheckNewIntent(sessionId: SID, taskId: "t-1")
        let parkedCursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: parkedCursor, timeout: 5, matching: {
            $0.method == "worker/activity" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/activity")
            Issue.record("checkNew tail never parked")
            return
        }
        // 同一测试回合内「放行 + 立即重新挂门」(终审: 消除竞态):
        // ungate 只放行当前 parked 的尾页; 重新挂门是同步代码, 在
        // 任何被恢复的 continuation 运行前就位 —— 尾页落地后同步
        // 派发的补链第一页必然也被 park, 不可能漏跑。
        // 补链等待游标在放行前固定 —— 此后出现的 parked 条目严格
        // 属于补链页(尾页的 parked 已在游标之前), 不存在「补链在
        // 游标捕获前已挂起」的漏检。
        let fillCursor = harness.log.cursor()
        conn.ungate("worker/activity")
        conn.gate("worker/activity")
        // 尾页落地(不相接暂存): end 推进、complete 翻 true —— 以
        // 「end 已推进」为同步点。
        await expectPublished("tail landed, end advanced", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.merger.end == grown.end
        }
        // 补链第一页必须明确 parked —— 竞态在这里被钉死: 不是
        // 「碰巧还在途」, 是传输层证明它挂起了。
        guard await harness.log.nextBounded(after: fillCursor, timeout: 5, matching: {
            $0.method == "worker/activity" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/activity")
            Issue.record("the bridging fill never parked")
            return
        }
        #expect(harness.model.workerLookbacks[SID]?["t-1"]?.merger.hi == base.end,
                "尾页暂存未并入 —— hi 仍在旧 end")
        #expect(harness.model.workerLookbacks[SID]?["t-1"]?.merger.complete == true,
                "complete 先到 —— 复审场景的原子状态")
        #expect(harness.model.workerLookbacks[SID]?["t-1"]?.inFlight != nil,
                "补链第一页在途被门控 park —— 打断对象存在")
        harness.model.workerActivityPageDisappeared(sessionId: SID, taskId: "t-1")
        await expectPublished("fill voided by leaving", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.inFlight == nil
        }

        // 重开 (复审 P1-1 的核心断言): 「加载更早」消失(lo == 0),
        // 「检查新写入」消失(complete), 但「补齐剩余活动」必须出现。
        // 重开本身 0 次新请求 —— 出现即曝光, 曝光不是读取意图。
        let requestsBeforeReopen = befores.value.count
        harness.model.workerActivityPageAppeared(sessionId: SID, taskId: "t-1")
        #expect(befores.value.count == requestsBeforeReopen,
                "重开本身严格 0 次新增请求")
        let controls = harness.model.workerLookbackControls(sessionId: SID, taskId: "t-1")
        #expect(!controls.canLoadEarlier, "已读到文件头 —— 无「加载更早」")
        #expect(!controls.canCheckNew, "complete —— 无「检查新写入」")
        #expect(controls.canResumeGap,
                "complete 且 hi < end —— 「补齐剩余活动」必须出现")

        // 点「补齐剩余活动」: 放行全部 parked(作废的桥接页回包
        // 被代际复核丢弃), 自动补链在有限步内把 hi 推到 end。
        conn.ungate("worker/activity")
        harness.model.userLookbackCheckNewIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("gap resumed and filled", harness.model.$workerLookbacks) {
            let state = $0[SID]?["t-1"]
            return state?.merger.hi == grown.end && state?.inFlight == nil
        }
        let finalState = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(finalState?.merger.hi == grown.end, "[H, end) 补齐")
        #expect(finalState?.merger.tilesContinuously() == true, "区间不重不漏")
        #expect(finalState?.entries.count == 7, "七行全部投影")
        let finalControls = harness.model.workerLookbackControls(sessionId: SID, taskId: "t-1")
        #expect(!finalControls.canResumeGap, "补满后入口消失")
        #expect(finalControls.reachedEarliest, "complete 且 [0, end) 读满")
    }

    /// 单页非法的暂存页在模型层被拒 (复审 P1-2): 服务器回一份单
    /// 页即非法的回包(写序违背)—— 错误记录, 合并机与条目保持
    /// 空态, 绝不混入缓存; 修复后重试干净落地。
    @Test func intrinsicallyBadPageNeverPollutesTheCache() async throws {
        let harness = makeHarness()
        var bad = LbDoc()
        bad.append(lbFragLine(o: 0, u: 0, k: "text", i: 0, n: 3, d: "a"))
        bad.append(lbFragLine(o: 0, u: 0, k: "text", i: 2, n: 3, d: "c"))
        let doc = UnsafeBox<LbDoc>(bad)
        let servedEnd = UnsafeBox(bad.end)
        let broken = UnsafeBox(true)
        let befores = UnsafeBox<[UInt64?]>([])
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                guard method == "worker/activity" else { return original(method, params) }
                var before: UInt64?
                if let value = params?["before"]?.number { before = UInt64(value) }
                var recorded = befores.value
                recorded.append(before)
                befores.set(recorded)
                return doc.value.resultJSON(
                    before: before, upTo: servedEnd.value,
                    maxBytes: 65_536, derived: "gen-a",
                    readThrough: 1_000, complete: true)
            }
        }
        await boot(harness)
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("bad page rejected", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.error != nil && $0[SID]?["t-1"]?.inFlight == nil
        }
        let errored = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(errored?.merger.mergedLines().isEmpty == true,
                "单页非法的回包一片也不进缓存")
        #expect(errored?.merger.established == false, "坏页连建立都不发生")
        #expect(errored?.entries.isEmpty == true)
        // 修复来源: 合法两行 —— 重试干净落地。
        var fixed = LbDoc()
        fixed.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("healed")))
        doc.set(fixed)
        servedEnd.set(fixed.end)
        harness.model.userLookbackRetryIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("retry lands clean content", harness.model.$workerLookbacks) {
            let state = $0[SID]?["t-1"]
            return state?.error == nil && state?.entries.count == 1
        }
        #expect(broken.value == true)
    }

    /// 向旧页投影失败的重试重读该旧页 (复审 P1-2): 跨边界投影违
    /// 背在向旧补页时爆炸 —— 错误记录、failureNeedsFreshTail ==
    /// false、failedDirection == .backward; 修复后点重试, 实际重发
    /// `before: lo` 并恢复。
    @Test func backwardProjectionFailureRetriesTheSamePage() async throws {
        let harness = makeHarness()
        // 跨边界组合违背的诚实形状: 文件被腐蚀 —— 第一行序号 5
        // (本应小于后行), 后两行序号 1/2。逐页向旧读时每页单看都
        // 合法; 只有当腐蚀行并入、与缓存后缀组合时, u0 序号倒退才
        // 显形。修复是等长改序(序号换成 0, 字节布局不动), 所以重
        // 读同一 before 能真正恢复 —— 这是唯一诚实的修复形状:
        // 跨代 positions 漂移的「修复」只会让重读永远非法。
        var initial = LbDoc()
        initial.append(lbFragLine(o: 5, u: 0, k: "text", d: padded("corrupted-head")))
        initial.append(lbFragLine(o: 1, u: 0, k: "text", d: padded("middle-line")))
        initial.append(lbFragLine(o: 2, u: 0, k: "text", d: padded("tail-line")))
        let doc = UnsafeBox(initial)
        let servedEnd = UnsafeBox(initial.end)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: servedEnd,
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(true), pageBytes: 150,
                           befores: befores)
        await boot(harness)
        // 首读尾页 L3(o2) —— 合法。再向旧一页 L2(o1): 组合 (1,2)
        // 递增, 仍然合法。
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("tail read landed", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.entries.count == 1 && $0[SID]?["t-1"]?.inFlight == nil
        }
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("second page still legal", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.entries.count == 2 && $0[SID]?["t-1"]?.inFlight == nil
        }
        // 向旧第三页 L1(o5): 并入后组合 (5,1,2) —— 序号倒退爆炸。
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("cross-boundary violation surfaced",
                              harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.error != nil && $0[SID]?["t-1"]?.inFlight == nil
        }
        let failed = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(failed?.failedDirection == .backward, "失败方向是向旧")
        #expect(failed?.failureNeedsFreshTail == false,
                "向旧页投影失败的重试重读该旧页 —— 不从新尾展开")
        // 原子提交: 坏页没有并入 —— hi 与条目仍是失败前的合法状态。
        #expect(failed?.entries.count == 2, "已读的合法内容原样保留")
        let loAtFailure = failed?.merger.lo
        #expect((loAtFailure ?? 0) > 0, "失败时合并机保持有效且未到头")
        let countAtFailure = befores.value.count

        // 修复来源: 序号等长改为 0 —— 组合 (0,1,2) 合法。点重试:
        // 必须重发 before: lo(向旧同一段), 而不是省略 before 的新尾。
        var healed = LbDoc()
        healed.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("corrupted-head")))
        healed.append(lbFragLine(o: 1, u: 0, k: "text", d: padded("middle-line")))
        healed.append(lbFragLine(o: 2, u: 0, k: "text", d: padded("tail-line")))
        #expect(healed.end == initial.end, "等长修复 —— 字节布局不动")
        doc.set(healed)
        harness.model.userLookbackRetryIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("retry re-reads the backward page",
                              harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.error == nil && $0[SID]?["t-1"]?.inFlight == nil
        }
        #expect(befores.value.count > countAtFailure, "重试确实发出了请求")
        #expect(befores.value.last == loAtFailure,
                "重试重发 before: lo —— 不是省略 before 的新尾")
        let recovered = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(recovered?.entries.count == 3, "修复后三行全部投影")
        #expect(recovered?.merger.lo == 0, "向旧到底")
        #expect(recovered?.merger.tilesContinuously() == true)
    }

    /// 同代合并冲突丢弃暂存 (终审 P1-1): 尾页单独合法、暂存后切
    /// 走; 重开点「补齐剩余活动」, 同代重读返回修正后的字节 ——
    /// 与旧暂存冲突 ⇒ 报错、丢弃旧暂存、failureNeedsFreshTail ==
    /// true; 点重试从新尾展开, 成功补齐 —— 绝不每次重试都撞上
    /// 同一份坏字节。
    @Test func stagedConflictDiscardsStagingAndRetryFills() async throws {
        let harness = makeHarness()
        // 5 行基础, 小预算逐页向旧翻到底 —— [0, base.end)。
        var base = LbDoc()
        for index in 0..<5 {
            base.append(lbFragLine(o: UInt64(index), u: 0, k: "text",
                                   d: padded("line-\(index)")))
        }
        let doc = UnsafeBox(base)
        let servedEnd = UnsafeBox(base.end)
        let complete = UnsafeBox(false)
        let mutateTail = UnsafeBox(false)
        let brokenTail = UnsafeBox(false)
        let befores = UnsafeBox<[UInt64?]>([])
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.errorRoute = { method, params in
                if method == "worker/activity" {
                    var before: UInt64?
                    if let value = params?["before"]?.number { before = UInt64(value) }
                    var recorded = befores.value
                    recorded.append(before)
                    befores.set(recorded)
                }
                return nil
            }
            conn.route = { method, params in
                guard method == "worker/activity" else { return original(method, params) }
                var before: UInt64?
                if let value = params?["before"]?.number { before = UInt64(value) }
                if mutateTail.value {
                    // 修正后的尾页: 字节与原版不同(等长改写) ——
                    // 与暂存中的旧尾页同位置冲突。
                    var mutated = LbDoc()
                    for index in 0..<5 {
                        mutated.append(lbFragLine(o: UInt64(index), u: 0, k: "text",
                                                  d: padded("line-\(index)")))
                    }
                    mutated.append(lbFragLine(o: 5, u: 0, k: "text", d: padded("MUTA-5")))
                    mutated.append(lbFragLine(o: 6, u: 0, k: "text", d: padded("MUTA-6")))
                    // 修复版: 与暂存内容一致(服务器回滚到一致状态)。
                    if !brokenTail.value {
                        var healed = LbDoc()
                        for index in 0..<5 {
                            healed.append(lbFragLine(o: UInt64(index), u: 0, k: "text",
                                                     d: padded("line-\(index)")))
                        }
                        healed.append(lbFragLine(o: 5, u: 0, k: "text", d: padded("line-5")))
                        healed.append(lbFragLine(o: 6, u: 0, k: "text", d: padded("line-6")))
                        return healed.resultJSON(
                            before: before, upTo: servedEnd.value,
                            maxBytes: 150, derived: "gen-a",
                            readThrough: 1_000, complete: complete.value)
                    }
                    return mutated.resultJSON(
                        before: before, upTo: servedEnd.value,
                        maxBytes: 150, derived: "gen-a",
                        readThrough: 1_000, complete: complete.value)
                }
                return doc.value.resultJSON(
                    before: before, upTo: servedEnd.value,
                    maxBytes: 150, derived: "gen-a",
                    readThrough: 1_000, complete: complete.value)
            }
        }
        await boot(harness)
        // 首读尾页 + 向旧翻到底。
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("tail first read", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.inFlight == nil && $0[SID]?["t-1"] != nil
        }
        var reachedHead = false
        for _ in 0..<12 {
            if harness.model.workerLookbacks[SID]?["t-1"]?.merger.lo == 0 {
                reachedHead = true
                break
            }
            harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
            await expectPublished("backward landed", harness.model.$workerLookbacks) {
                $0[SID]?["t-1"]?.inFlight == nil
            }
        }
        #expect(reachedHead)
        // 服务器追加两行(line-5/line-6), 尾页不相接暂存。
        var grown = doc.value
        grown.append(lbFragLine(o: 5, u: 0, k: "text", d: padded("line-5")))
        grown.append(lbFragLine(o: 6, u: 0, k: "text", d: padded("line-6")))
        doc.set(grown)
        servedEnd.set(grown.end)
        // 门控: 检查新写入的尾页落地、补链第一页 park, 然后切走 ——
        // 与 resume-gap 测试同形, 但这里需要的是暂存中的旧尾页。
        let conn = harness.factory.connection(0)
        conn.gate("worker/activity")
        harness.model.userLookbackCheckNewIntent(sessionId: SID, taskId: "t-1")
        let parkedCursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: parkedCursor, timeout: 5, matching: {
            $0.method == "worker/activity" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/activity")
            Issue.record("checkNew tail never parked")
            return
        }
        // 补链等待游标在放行前固定 —— 此后出现的 parked 条目严格
        // 属于补链页, 不存在「补链在游标捕获前已挂起」的漏检。
        let fillCursor = harness.log.cursor()
        conn.ungate("worker/activity")
        conn.gate("worker/activity")
        await expectPublished("staged tail landed", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.merger.end == grown.end
        }
        guard await harness.log.nextBounded(after: fillCursor, timeout: 5, matching: {
            $0.method == "worker/activity" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/activity")
            Issue.record("the bridging fill never parked")
            return
        }
        // 切走: 在途作废。暂存中留有「line-5/line-6」字节的旧尾页。
        harness.model.workerActivityPageDisappeared(sessionId: SID, taskId: "t-1")
        await expectPublished("fill voided", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.inFlight == nil
        }
        // 重开, 服务器返回修正后的尾页(MUTA-* 等长改写 —— 与暂存
        // 同位置不同字节): 点「补齐剩余活动」, 尾页重读 ⇒ 冲突!
        mutateTail.set(true)
        brokenTail.set(true)
        conn.ungate("worker/activity")
        harness.model.workerActivityPageAppeared(sessionId: SID, taskId: "t-1")
        harness.model.userLookbackCheckNewIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("conflict surfaced", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.error != nil && $0[SID]?["t-1"]?.inFlight == nil
        }
        let conflicted = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(conflicted?.failureNeedsFreshTail == true,
                "同代合并冲突的重试从新尾展开")
        #expect(conflicted?.entries.count == 5,
                "已读的连续区间与条目原样保留")
        #expect(conflicted?.merger.lo == 0 && conflicted?.merger.hi == base.end,
                "连续区间不动")
        // 重试在修正字节**持续生效**下进行 (终审必修 2): 服务器
        // 继续返回 MUTA-5/MUTA-6 —— 若 discardStaged 不存在或不完
        // 整, 重读必然再次撞上旧暂存的 line-5/line-6 字节报冲突,
        // 补链永远无法完成。成功补齐即证明脏暂存已被丢弃。
        #expect(brokenTail.value == true, "修正字节全程生效 —— 不回滚")
        harness.model.userLookbackRetryIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("retry fills the gap", harness.model.$workerLookbacks) {
            let state = $0[SID]?["t-1"]
            return state?.error == nil && state?.merger.hi == grown.end
                && state?.inFlight == nil
        }
        let recovered = harness.model.workerLookbacks[SID]?["t-1"]
        #expect(recovered?.merger.tilesContinuously() == true, "补齐后不重不漏")
        #expect(recovered?.entries.count == 7, "七行全部投影")
        // 旧前缀 5 行逐字保留 —— 连续区间从未被污染。
        for index in 0..<5 {
            if case let .text(text) = recovered?.entries[index].content {
                #expect(text == padded("line-\(index)"),
                        "前缀第 \(index) 行原文保留")
            } else {
                Issue.record("prefix row \(index) must be the original text")
            }
        }
        // 第 6、7 行正文恰是修正后的 MUTA 字节 —— 新读的内容落地,
        // 旧暂存的 line-5/line-6 字节无处藏身。
        if case let .text(text) = recovered?.entries[5].content {
            #expect(text == padded("MUTA-5"), "第六行是修正后的字节")
        } else {
            Issue.record("row 5 must be MUTA-5 text")
        }
        if case let .text(text) = recovered?.entries[6].content {
            #expect(text == padded("MUTA-6"), "第七行是修正后的字节")
        } else {
            Issue.record("row 6 must be MUTA-6 text")
        }
    }

    /// 发送前复核 (终审 P2-3): 派发与 Task 体执行在同一 MainActor
    /// 回合排队 —— 离场/退后台先到位时, 传输层一字节都不发。
    @Test func queuedButUnsentRequestsNeverReachTheTransport() async throws {
        // 离场形状 (终审必修 3): 意图派发后立即在同一 MainActor
        // 回合离场, 直接 await 旧请求自身的任务 —— 任务完成即
        // 发送前复核已执行, **在发起任何新读之前**断言传输层 0 次。
        let harness = makeHarness()
        var initial = LbDoc()
        initial.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("content")))
        let doc = UnsafeBox(initial)
        let servedEnd = UnsafeBox(initial.end)
        let befores = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness, doc: doc, servedEnd: servedEnd,
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(true), pageBytes: 65_536,
                           befores: befores)
        await boot(harness)
        let conn = harness.factory.connection(0)
        let sentBefore = conn.sentMethods().filter { $0 == "worker/activity" }.count
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        guard let oldTask = harness.model.workerLookbackInFlightTask(
            sessionId: SID, taskId: "t-1") else {
            Issue.record("no dispatched lookback task to pin")
            return
        }
        harness.model.workerActivityPageDisappeared(sessionId: SID, taskId: "t-1")
        // 任务完成 = 发送前复核已执行完毕。假连接的发送即发即录,
        // 计数单调 —— 此刻的计数就是这次请求的终态: 恰 0 次。
        await oldTask.value
        let sentAfterVoid = conn.sentMethods().filter { $0 == "worker/activity" }.count
        #expect(sentAfterVoid - sentBefore == 0,
                "离场压掉的那次请求在传输层 0 次发送 —— 发起任何新读之前")

        // 离场作废后新读照常(恢复曝光), 证明模型未被永久抑制。
        harness.model.workerActivityPageAppeared(sessionId: SID, taskId: "t-1")
        harness.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("the fresh intent does dispatch", harness.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.inFlight == nil && $0[SID]?["t-1"] != nil
        }
        let sentTotal = conn.sentMethods().filter { $0 == "worker/activity" }.count
        #expect(sentTotal - sentBefore == 1,
                "新读是唯一的真实发送 —— 恰一发")

        // 退后台形状: 同样的回合语义, 换成 sceneBecameInactive,
        // 同样在任何新读之前断言 0 次发送。
        let harness2 = makeHarness()
        var initial2 = LbDoc()
        initial2.append(lbFragLine(o: 0, u: 0, k: "text", d: padded("content")))
        let doc2 = UnsafeBox(initial2)
        let befores2 = UnsafeBox<[UInt64?]>([])
        wireActivityServer(harness2, doc: doc2, servedEnd: UnsafeBox(initial2.end),
                           derived: UnsafeBox("gen-a"), readThrough: UnsafeBox(1_000),
                           complete: UnsafeBox(true), pageBytes: 65_536,
                           befores: befores2)
        await boot(harness2)
        let conn2 = harness2.factory.connection(0)
        harness2.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        guard let oldTask2 = harness2.model.workerLookbackInFlightTask(
            sessionId: SID, taskId: "t-1") else {
            Issue.record("no dispatched lookback task to pin (background shape)")
            return
        }
        harness2.model.sceneBecameInactive()
        await oldTask2.value
        let sent2AfterVoid = conn2.sentMethods().filter { $0 == "worker/activity" }.count
        #expect(sent2AfterVoid == 0,
                "退后台压掉的那次请求在传输层 0 次发送 —— 发起任何新读之前")
        // 恢复活跃后新读照常。
        harness2.model.sceneBecameActive()
        harness2.model.workerActivityPageAppeared(sessionId: SID, taskId: "t-1")
        harness2.model.userLookbackBackwardIntent(sessionId: SID, taskId: "t-1")
        await expectPublished("post-foreground read lands", harness2.model.$workerLookbacks) {
            $0[SID]?["t-1"]?.entries.count == 1 && $0[SID]?["t-1"]?.inFlight == nil
        }
        let sent2 = conn2.sentMethods().filter { $0 == "worker/activity" }.count
        #expect(sent2 == 1, "新读是唯一真实发送 —— 恰一发")
    }
}

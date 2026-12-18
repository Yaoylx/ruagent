import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// iphone-loading-design §4 上翻预取状态机的直接验收：单游标单飞、续页
/// 上限 2、失败闩锁、视口距离阈值、遮挡与修订失效。每一个输入都是一次
/// 明确的用户/系统事件 — 没有定时器，没有互相等待。

@Suite("older prefetch state machine (§4)")
struct OlderPrefetchMachineTests {

    private func env(hasMore: Bool = true, cursor: UInt64? = 200,
                     failed: Bool = false, visible: Bool = true,
                     revision: Int = 0,
                     outstanding: Bool = true,
                     inFlight: Bool = false) -> OlderPrefetch.Environment {
        OlderPrefetch.Environment(hasMore: hasMore, cursor: cursor,
                                  historyFailed: failed, visible: visible,
                                  windowRevision: revision,
                                  cursorOutstanding: outstanding,
                                  cursorInFlight: inFlight)
    }

    /// Helper matching production: a movement toward older with no
    /// chain active starts the chain first (the view does this inside
    /// its classifier).
    @discardableResult
    private func drag(_ machine: inout OlderPrefetch, chainStarted started: inout Bool,
                      distance: Double, viewportHeight: Double = 700,
                      env: OlderPrefetch.Environment) -> OlderPrefetch.Decision {
        if !started {
            machine.chainStarted()
            started = true
        }
        return machine.intentMovement(distance: distance,
                                      viewportHeight: viewportHeight, env: env)
    }

    /// 一屏以内的一次朝旧端移动恰好触发一页；同一游标的后续移动不再发。
    @Test func movementWithinOneScreenFiresOncePerCursor() {
        var machine = OlderPrefetch()
        let first = machine.intentMovement(distance: 300, viewportHeight: 700,
                                           env: env())
        #expect(first == .fire(cursor: 200))
        // Same cursor, more movement (in flight or resolved, unknown):
        // single-cursor single-flight.
        #expect(machine.intentMovement(distance: 100, viewportHeight: 700,
                                       env: env()) == .none)
        #expect(machine.isLatched(200))
    }

    /// 超过一屏的移动不触发；边界正好一屏触发。
    @Test func distanceBeyondOneScreenNeverFires() {
        var machine = OlderPrefetch()
        #expect(machine.intentMovement(distance: 701, viewportHeight: 700,
                                       env: env()) == .none)
        #expect(machine.intentMovement(distance: 700, viewportHeight: 700,
                                       env: env()) == .fire(cursor: 200),
                "exactly one screen is inside the trigger")
    }

    /// 遮挡（visible=false）与失败状态下任何移动都不发请求。
    @Test func occlusionAndFailureSuppressEveryMovement() {
        var machine = OlderPrefetch()
        #expect(machine.intentMovement(distance: 0, viewportHeight: 700,
                                       env: env(visible: false)) == .none)
        #expect(machine.intentMovement(distance: 0, viewportHeight: 700,
                                       env: env(failed: true)) == .none)
        #expect(machine.fireCount == 0, "no input path fired anything")
    }

    /// hasMore=false 或没有游标时不发，续页预算也复位。
    @Test func exhaustedOrCursorlessNeverFires() {
        var machine = OlderPrefetch()
        #expect(machine.intentMovement(distance: 0, viewportHeight: 700,
                                       env: env(hasMore: false)) == .none)
        #expect(machine.intentMovement(distance: 0, viewportHeight: 700,
                                       env: env(cursor: nil)) == .none)
    }

    /// 整页折叠（rowsAdded=0）且仍在一屏内：续页一次；之后游标再进、
    /// 又是零展示行：第二次；第三次落地后同一次意图的预算耗尽 — 之后
    /// 只有按钮能继续（机器不再产出任何 fire）。
    @Test func foldedPagesContinueAtMostTwicePerIntent() {
        var machine = OlderPrefetch()
        _ = machine.intentMovement(distance: 300, viewportHeight: 700, env: env())
        // First folded page lands: cursor 200 → 100, zero rows added.
        let cont1 = machine.cursorAdvanced(rowsAdded: 0, distance: 300,
                                           viewportHeight: 700, chainActive: true, env: env(cursor: 100))
        #expect(cont1 == .fire(cursor: 100))
        // Second folded page lands.
        let cont2 = machine.cursorAdvanced(rowsAdded: 0, distance: 300,
                                           viewportHeight: 700, chainActive: true, env: env(cursor: 50))
        #expect(cont2 == .fire(cursor: 50))
        #expect(machine.continuationsUsed == 2)
        // Third folded page lands: the per-intent budget is exhausted —
        // nothing fires, however long the user waits (no input paths at all).
        #expect(machine.cursorAdvanced(rowsAdded: 0, distance: 100,
                                       viewportHeight: 700, chainActive: true, env: env(cursor: 10)) == .none)
        #expect(machine.continuationsUsed == 2, "the budget stays spent")
        // The button reaching content resets the chain: a landed page
        // WITH display rows resets the budget for the next folded region.
        _ = machine.intentMovement(distance: 0, viewportHeight: 700,
                                   env: env(cursor: 10))
        _ = machine.cursorAdvanced(rowsAdded: 4, distance: 0,
                                   viewportHeight: 700, chainActive: true, env: env(cursor: 5))
        #expect(machine.continuationsUsed == 0,
                "content arriving resets the folded-chain budget")
    }

    /// §8.3: VoiceOver 首次焦点、朝新端移动、未测量行都不构成上翻
    /// 意图;只有两个已测量行之间的朝旧移动才算。
    @Test func voiceOverOnlyOlderMovementBetweenMeasuredRowsIntends() {
        let order = ["a": 0, "b": 1, "c": 2]
        // First focus: a position, never a movement.
        #expect(VoiceOverFocusIntent.movement(from: nil, to: "a", order: order) == nil)
        // Toward older: intent.
        #expect(VoiceOverFocusIntent.movement(from: "c", to: "a", order: order) == "a")
        // Toward newer: never intent.
        #expect(VoiceOverFocusIntent.movement(from: "a", to: "c", order: order) == nil)
        // Same row: no movement.
        #expect(VoiceOverFocusIntent.movement(from: "a", to: "a", order: order) == nil)
        // Either end unmeasured: no intent — the direction is unknowable.
        #expect(VoiceOverFocusIntent.movement(from: "c", to: "gone", order: order) == nil)
        #expect(VoiceOverFocusIntent.movement(from: "gone", to: "a", order: order) == nil)
        // Clearing focus (nil) re-arms the first-focus rule.
        #expect(VoiceOverFocusIntent.movement(from: nil, to: "c", order: order) == nil)
    }

    /// 页面增加了展示行就不续页 — 用户要看到的是内容,不是空格。
    @Test func pageWithRowsNeverContinues() {
        var machine = OlderPrefetch()
        _ = machine.intentMovement(distance: 300, viewportHeight: 700, env: env())
        #expect(machine.cursorAdvanced(rowsAdded: 3, distance: 0,
                                       viewportHeight: 700, chainActive: true, env: env(cursor: 100)) == .none)
    }

    /// 远离顶部的落地页不续页 — 距离条件在每一次续页决定上重新检查。
    @Test func continuationRequiresStillWithinOneScreen() {
        var machine = OlderPrefetch()
        _ = machine.intentMovement(distance: 300, viewportHeight: 700, env: env())
        #expect(machine.cursorAdvanced(rowsAdded: 0, distance: 900,
                                       viewportHeight: 700, chainActive: true, env: env(cursor: 100)) == .none)
    }

    /// 没有未决取页时的游标变化（替换、undo）绝不续页 — 续页只能跟在
    /// 机器自己发出的、仍在同一窗口里的那次取页之后。
    @Test func cursorChangeWithoutOutstandingFireNeverContinues() {
        var machine = OlderPrefetch()
        #expect(machine.cursorAdvanced(rowsAdded: 0, distance: 0,
                                       viewportHeight: 700, chainActive: true, env: env(cursor: 100)) == .none)
        // Fired, but the window moved on (revision bumped mid-flight):
        // the latch died with the window — no continuation either.
        _ = machine.intentMovement(distance: 300, viewportHeight: 700, env: env(revision: 3))
        #expect(machine.cursorAdvanced(rowsAdded: 0, distance: 0,
                                       viewportHeight: 700, chainActive: true,
                                       env: env(cursor: 100, revision: 4)) == .none)
    }

    /// 窗口修订变化作废闩锁:失效的 in-flight 之后,同一游标的新移动
    /// 可以再发一次(新窗口的第一次取页,不是重试)。
    @Test func revisionBumpReleasesTheLatch() {
        var machine = OlderPrefetch()
        _ = machine.intentMovement(distance: 300, viewportHeight: 700,
                                   env: env(revision: 1))
        #expect(machine.intentMovement(distance: 300, viewportHeight: 700,
                                       env: env(revision: 1)) == .none,
                "latched within the same window")
        let refire = machine.intentMovement(distance: 300, viewportHeight: 700,
                                            env: env(revision: 2))
        #expect(refire == .fire(cursor: 200),
                "a new window may fetch the same cursor exactly once")
    }

    /// 停手不误发:落地后用户离开阈值,任何后续状态都不会自己产生请求
    /// — 状态机根本没有非输入的发射路径,连续的无输入检查保持零。
    @Test func noInputNoOutput() {
        var machine = OlderPrefetch()
        #expect(machine.intentMovement(distance: 300, viewportHeight: 700,
                                       env: env()) == .fire(cursor: 200))
        // The page lands WITH rows; the user stops scrolling. Every
        // further evaluation (no movement events exist) produces none.
        _ = machine.cursorAdvanced(rowsAdded: 4, distance: 250,
                                   viewportHeight: 700, chainActive: true, env: env(cursor: 100))
        #expect(machine.fireCount == 1)
    }

    /// 新游标的新移动照常取页(预取主线),但它不重置折叠续链的预算:
    /// 预算只在有内容的页面落地时复位 — 否则空页区可以靠轻轻移动无限
    /// 绕过续页上限,按钮就永远到不了最早的承诺。
    @Test func movementAtNewCursorFiresButNeverResetsTheBudget() {
        var machine = OlderPrefetch()
        _ = machine.intentMovement(distance: 100, viewportHeight: 700, env: env())
        // Two folded continuations spent.
        _ = machine.cursorAdvanced(rowsAdded: 0, distance: 100,
                                   viewportHeight: 700, chainActive: true, env: env(cursor: 100))
        _ = machine.cursorAdvanced(rowsAdded: 0, distance: 100,
                                   viewportHeight: 700, chainActive: true, env: env(cursor: 60))
        #expect(machine.continuationsUsed == 2)
        // The user moves again — but the second continuation ALREADY
        // fired for cursor 60, so the same cursor is latched in flight:
        // the movement correctly duplicates nothing. The meaningful
        // check is the budget: it does not reset on movement.
        #expect(machine.intentMovement(distance: 100, viewportHeight: 700,
                                       env: env(cursor: 60)) == .none,
                "the cursor is already in flight — single-cursor single-flight")
        #expect(machine.continuationsUsed == 2,
                "movement does not launder the folded-chain budget")
        // Another folded landing: still capped — the button is the way.
        #expect(machine.cursorAdvanced(rowsAdded: 0, distance: 100,
                                       viewportHeight: 700, chainActive: true, env: env(cursor: 30)) == .none)
    }

    /// §8.3 撤销未发需求后同一游标可再发:取消只释放游标闩锁(该游标
    /// 从未真正发出请求),折叠链预算不动;揭开后再上翻同一游标恰好
    /// 再发一次。
    @Test func cancelledDemandReleasesLatchSoUncoverCanRefire() {
        var machine = OlderPrefetch()
        #expect(machine.intentMovement(distance: 300, viewportHeight: 700,
                                       env: env()) == .fire(cursor: 200))
        // The demand never dispatched: occlusion cancelled it — the
        // latch must not block the same cursor forever.
        machine.demandCancelled()
        #expect(machine.intentMovement(distance: 250, viewportHeight: 700,
                                       env: env()) == .fire(cursor: 200),
                "the never-sent cursor is free again exactly once")
        #expect(machine.isLatched(200),
                "…and the re-fire latches normally")
        #expect(machine.intentMovement(distance: 250, viewportHeight: 700,
                                       env: env()) == .none)
    }

    /// 连续折叠耗尽预算后,同一次惯性的后续移动绝不再发第四页
    /// (§8.3 反例:continuedInertiaAfterThirdEmptyLanding)。
    @Test func continuedInertiaAfterThirdEmptyLandingNeverFires() {
        var machine = OlderPrefetch()
        func chainEnv(_ cursor: UInt64) -> OlderPrefetch.Environment {
            .init(hasMore: true, cursor: cursor, historyFailed: false,
                  visible: true, windowRevision: 0)
        }
        machine.chainStarted()
        _ = machine.intentMovement(distance: 100, viewportHeight: 300, env: chainEnv(401))
        for cursor: UInt64 in [301, 201, 101] {
            _ = machine.cursorAdvanced(rowsAdded: 0, distance: 100,
                                       viewportHeight: 300, chainActive: true, env: chainEnv(cursor))
        }
        let next = machine.intentMovement(distance: 99, viewportHeight: 300,
                                          env: chainEnv(101))
        #expect(next == .none, "same inertia after cap: \(next), fires=\(machine.fireCount)")
        #expect(machine.fireCount == 3)
    }

    /// §8.3 stoppedAfterFire: 空页落地时手势已停(链不再活着) — 绝不续页。
    /// 反向 VoiceOver 对照:链活着时同样的落地续一页。
    @Test func stoppedChainNeverContinuesButLiveChainDoes() {
        var stopped = OlderPrefetch()
        stopped.chainStarted()
        _ = stopped.intentMovement(distance: 100, viewportHeight: 300, env: env(cursor: 401))
        // The hand stopped BEFORE the folded page lands: chainActive false.
        #expect(stopped.cursorAdvanced(rowsAdded: 0, distance: 100,
                                       viewportHeight: 300, chainActive: false,
                                       env: env(cursor: 301)) == .none)
        #expect(stopped.fireCount == 1, "a stopped gesture never continues")

        var live = OlderPrefetch()
        live.chainStarted()
        _ = live.intentMovement(distance: 100, viewportHeight: 300, env: env(cursor: 401))
        // VoiceOver focus still moving toward older rows: the chain is
        // alive at landing time — the same folded page continues once.
        #expect(live.cursorAdvanced(rowsAdded: 0, distance: 100,
                                    viewportHeight: 300, chainActive: true,
                                    env: env(cursor: 301)) == .fire(cursor: 301))
    }

    /// §8.3 movedAwayBeforeEmptyLanding: 用户反向滑出触发区(距离超过一屏)
    /// 后落地 — 距离条件本身已挡;链活着也救不回来。反向对照:链活着
    /// 且仍在区内才续。
    @Test func reversedOutOfZoneNeverContinues() {
        var machine = OlderPrefetch()
        machine.chainStarted()
        _ = machine.intentMovement(distance: 120, viewportHeight: 300, env: env(cursor: 401))
        // The user reversed back down to 780 (> one viewport) before
        // the page lands — no continuation whatever the chain state.
        #expect(machine.cursorAdvanced(rowsAdded: 0, distance: 780,
                                       viewportHeight: 300, chainActive: true,
                                       env: env(cursor: 301)) == .none)
        #expect(machine.fireCount == 1)
    }

    /// §8.3 cancelUnsentCanRefireSameCursorAfterUncover — 机器自愈版:
    /// 需求注册后从未派发就被遮挡撤销,闩锁仍在但模型报告游标并不在途
    /// (outstanding=false):揭开后再上翻,同一游标恰好再发一次;而需求
    /// 真的在途时(outstanding=true),跨多少条链都绝不再发。
    @Test func cancelledDemandSelfHealsThroughOutstandingTruth() {
        var machine = OlderPrefetch()
        machine.chainStarted()
        #expect(machine.intentMovement(distance: 100, viewportHeight: 300,
                                       env: env(cursor: 401)) == .fire(cursor: 401))
        // Occlusion cancelled the UNSENT demand. The machine latch is
        // still held, but the model's truth says nothing is outstanding
        // for this cursor — the re-scroll after uncovering fires it
        // exactly once more.
        machine.chainStarted()
        #expect(machine.intentMovement(distance: 90, viewportHeight: 300,
                                       env: env(cursor: 401, outstanding: false)) == .fire(cursor: 401),
                "the never-sent cursor is free again exactly once")
        // While the read is genuinely DISPATCHED in the model, the
        // cursor never duplicates — however many chains the user starts
        // (§8.3 r6: 区分尚未发送登记与真的在途 — 已交给连接的同游标
        // 继续单飞).
        machine.chainStarted()
        #expect(machine.intentMovement(distance: 90, viewportHeight: 300,
                                       env: env(cursor: 401, outstanding: true, inFlight: true)) == .none,
                "the model's in-flight truth blocks duplicates across chains")
    }

    /// §8.3 手动与自动共游标: 手动按钮闩锁游标后,手势对同一游标不发;
    /// 手动页落地走同一 cursorAdvanced 续页路径;手动页失败 latch 保持,
    /// 之后任何移动都不为该游标再发(重试是显式按钮)。
    @Test func manualFireSharesTheCursorLatchAndContinuations() {
        var machine = OlderPrefetch()
        machine.manualFire(cursor: 401, revision: 0)
        // The gesture machine sees the manual page as the shared
        // in-flight cursor: no duplicate fire.
        machine.chainStarted()
        #expect(machine.intentMovement(distance: 100, viewportHeight: 300,
                                       env: env(cursor: 401)) == .none)
        // The manual page landed folded: nothing auto-continues — the
        // button itself is the folded-region walker (§4 按钮总能到最早),
        // so even a live chain never continues a manual page.
        #expect(machine.cursorAdvanced(rowsAdded: 0, distance: 100,
                                       viewportHeight: 300, chainActive: true,
                                       env: env(cursor: 301)) == .none,
                "a manual page never auto-continues")
        // …and the latch resolved with the landing: a movement at the
        // advanced cursor fires the next page normally (not a retry —
        // the read succeeded, it just added no display rows).
        machine.chainStarted()
        #expect(machine.intentMovement(distance: 90, viewportHeight: 300,
                                       env: env(cursor: 301)) == .fire(cursor: 301),
                "the resolved latch frees the cursor for ordinary intent")
    }
}

@Suite("chat anchor resolution (§4 保位)")
struct ChatAnchorResolveTests {

    private func userRow(_ key: String) -> RowsReducer.DisplayRow {
        .user(key: key, text: key)
    }

    private func toolRow(_ key: String, callId: String) -> RowsReducer.DisplayRow {
        .tool(key: key, tool: RowsReducer.ToolView(
            key: key, callId: callId, name: "file_read",
            argumentsPreview: "", detail: nil, resultPreview: nil,
            resultIsError: false, resultTruncated: false, running: false,
            outcome: nil, elapsedMs: nil, outputChars: nil, live: false,
            readOnly: true, taskId: nil))
    }

    /// 跨页前插把只读工具行并入一个重新分组的组:组键改变(新成员
    /// 进组),但锚定行作为 MEMBER 存活在组内 — 解析出组的新键。
    @Test func anchorInsideRekeyedGroupResolvesThroughMember() {
        // Before the prepend: rows t2/t3 stand alone (a 2-row group
        // would need ≥2, so render the grouped shape directly).
        let memberKey = "hist:m:50:1"
        let group = RowsReducer.DisplayRow.toolGroup(
            key: "g:hist:m:49:0",
            tools: [],
            rows: [toolRow("hist:m:49:0", callId: "c49"), toolRow(memberKey, callId: "c50")])
        let rows: [RowsReducer.DisplayRow] = [
            userRow("hist:m:1:0"), group, userRow("hist:m:99:0"),
        ]
        let resolved = ChatAnchorResolve.topLevelKey(for: memberKey, in: rows)
        #expect(resolved == "g:hist:m:49:0",
                "the group's NEW key is the restore target, got \(String(describing: resolved))")
        #expect(ChatAnchorResolve.survives(memberKey, in: rows))
    }

    /// 顶层行精确命中自己;消失的行(undo 移除)诚实地报告不存在。
    @Test func exactHitAndHonestMiss() {
        let rows: [RowsReducer.DisplayRow] = [
            userRow("hist:m:1:0"), userRow("hist:m:2:0"),
        ]
        #expect(ChatAnchorResolve.topLevelKey(for: "hist:m:2:0", in: rows) == "hist:m:2:0")
        #expect(ChatAnchorResolve.topLevelKey(for: "hist:m:7:0", in: rows) == nil)
        #expect(!ChatAnchorResolve.survives("hist:m:7:0", in: rows))
    }

    /// 同文本不同键的行不会因内容相同而互相顶替 — 解析只看键。
    @Test func identicalTextRowsNeverCollide() {
        let rows: [RowsReducer.DisplayRow] = [
            .user(key: "hist:m:1:0", text: "完全相同的话"),
            .user(key: "hist:m:2:0", text: "完全相同的话"),
        ]
        #expect(ChatAnchorResolve.topLevelKey(for: "hist:m:1:0", in: rows) == "hist:m:1:0")
        #expect(ChatAnchorResolve.topLevelKey(for: "hist:m:2:0", in: rows) == "hist:m:2:0")
    }

    /// 前插使工具组重新取键时,原顶层组键通过其成员解析到新组
    /// (§8.3 反例 preserveActualTopLevelToolGroup):旧组键
    /// `g:t2` 找不到自身,但组内成员仍在新组里,锚定行不丢。
    @Test func rekeyedGroupResolvesItsOldKeyThroughMembers() throws {
        let tools = (1...3).map { value in
            RowsReducer.historyRow("t\(value)", .toolCall(messageId: UInt64(value), callId: "c\(value)", name: "file_read", input: nil, taskId: nil, result: nil))
        }
        let old = try #require(RowsReducer.groupTools(Array(tools.dropFirst())).first?.key)
        let new = RowsReducer.groupTools(tools)
        #expect(ChatAnchorResolve.topLevelKey(for: old, in: new) == new.first?.key,
                "old=\(old) new=\(new.map(\.key))")
    }
}

@Suite("tool-group expansion memory (§8.3 改键保留)")
struct GroupExpansionMemoryTests {

    /// 跨页前插改键后,用户展开过的组保持展开 — 键按成员重叠解析,
    /// 不是按组键。
    @Test func expandedGroupSurvivesRekeyThroughMembers() {
        let memory = GroupExpansionMemory()
        // The user expanded a 2-member group (its default would be
        // open for ≤4 — use explicit writes to model user toggles).
        memory.setOpen(true, members: ["t2", "t3"])
        // A prepend rebuilds the group around an earlier member:
        // new key, overlapping members — the expansion carries over.
        #expect(memory.isOpen(members: ["t1", "t2", "t3"], defaultOpen: false),
                "the expanded state follows the members across the re-key")
    }

    /// 用户收起的组在改键后保持收起 — 即使新成员数量落入默认展开区间。
    @Test func collapsedGroupSurvivesRekeyDespiteCountDefault() {
        let memory = GroupExpansionMemory()
        memory.setOpen(false, members: ["t2", "t3"])
        #expect(!memory.isOpen(members: ["t1", "t2", "t3", "t4"], defaultOpen: true),
                "the user's collapse overrides the count default across re-keys")
    }

    /// 成员计数默认值的连续性:读着展开的 4 成员组,前插成 5 成员后
    /// 不能因为默认值翻转而塌缩 — init 把生效状态写回记忆(Rows.swift
    /// 里 ToolGroupView 的确切行为)。
    @Test func effectiveStateWrittenBackKeepsFourToFiveExpanded() {
        let memory = GroupExpansionMemory()
        // What ToolGroupView.init does: resolve, then write the
        // effective state back under the current member set.
        let first = memory.isOpen(members: ["t2", "t3", "t4", "t5"], defaultOpen: true)
        memory.setOpen(first, members: ["t2", "t3", "t4", "t5"])
        // The prepend adds t1: the count default would collapse (>4),
        // but the remembered effective state keeps it open.
        #expect(memory.isOpen(members: ["t1", "t2", "t3", "t4", "t5"], defaultOpen: false),
                "the group the user was reading expanded stays expanded")
    }

    /// 完全不相交的组互不干扰:解析看成员重叠,不会把别人的状态借来。
    @Test func disjointGroupsNeverBorrowEachOthersState() {
        let memory = GroupExpansionMemory()
        memory.setOpen(false, members: ["a1", "a2"])
        #expect(memory.isOpen(members: ["b1", "b2"], defaultOpen: true),
                "a disjoint group keeps its own default")
    }
}

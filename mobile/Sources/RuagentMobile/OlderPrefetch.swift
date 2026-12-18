import Foundation

/// 聊天上翻预取的纯状态机 (iphone-loading-design-20261203 §4)。
///
/// 只有浏览意图（视口朝旧端移动：拖动、惯性、VoiceOver 滚动都会改变偏移，
/// 或 VoiceOver 焦点移到更早的行）才允许预取；布局、程序滚动、尾增、遮挡
/// 造成的偏移变化在视图层就被过滤，从不作为事件进入这里。状态机本身的
/// 不变量：
///
/// - 单游标单飞：同一游标值最多触发一次自动取页（`lastFired` 闩锁）；取页
///   途中窗口失效（revision 变化）则闩锁作废，重新滚动可再取。
/// - 失败不自动重试：游标未变而错误出现时闩锁保持，之后任何移动都不会为
///   这个游标再发请求；手动「重试」按钮是唯一的回头路（它直接走模型的
///   `loadOlderHistory`，不经此机器）。
/// - 展示行不足续页：一页落地后游标前移，若该页没有增加任何展示行、视口
///   顶端距已加载顶端仍在一屏以内，同一次意图最多续 2 页；之后只能按按钮。
/// - 停手不误发：事件只有移动、落地、焦点三类，没有任何定时或布局驱动
///   的发射路径 — 没有输入就没有输出。
public struct OlderPrefetch: Equatable, Sendable {

    /// The machine-visible facts, fed by the view at each event — never
    /// read off the model mid-decision.
    public struct Environment: Equatable, Sendable {
        /// Server says more pages exist before the cursor.
        public var hasMore: Bool
        /// Oldest-end paging cursor (firstMessageId of the oldest page).
        public var cursor: UInt64?
        /// A historyReadFailed error is currently displayed.
        public var historyFailed: Bool
        /// The transcript is the actually-visible surface.
        public var visible: Bool
        /// The window machine revision: any subscription break / undo /
        /// connection switch invalidates in-flight pages and their latch.
        public var windowRevision: Int
        /// The MODEL's live truth whether `cursor`'s older read is
        /// dispatched-in-flight or registered as an unsent demand. This
        /// is what makes the machine's same-cursor latch honest: a
        /// demand cancelled before dispatch (occlusion, leaving) is not
        /// outstanding, so the cursor may fire exactly once more after
        /// the surface uncovers (§8.3: 揭开可再发).
        public var cursorOutstanding: Bool
        /// The dispatched-in-flight truth alone (区分尚未发送
        /// 登记与真的在途): a genuinely dispatched read blocks duplicates
        /// across ANY input generation, while a not-yet-sent registration
        /// belongs to its input — a valid newer input may take the same
        /// cursor over.
        public var cursorInFlight: Bool

        public init(hasMore: Bool, cursor: UInt64?, historyFailed: Bool,
                    visible: Bool, windowRevision: Int,
                    cursorOutstanding: Bool = false,
                    cursorInFlight: Bool = false) {
            self.hasMore = hasMore
            self.cursor = cursor
            self.historyFailed = historyFailed
            self.visible = visible
            self.windowRevision = windowRevision
            self.cursorOutstanding = cursorOutstanding
            self.cursorInFlight = cursorInFlight
        }
    }

    public enum Decision: Equatable, Sendable {
        /// Fire exactly one page request for this cursor.
        case fire(cursor: UInt64)
        case none
    }

    /// The cursor the machine fired for and the window revision at fire
    /// time. It latches until the cursor advances (page landed) — a
    /// failure leaves it in place so nothing automatic ever retries it.
    private var firedCursor: UInt64?
    private var firedRevision: Int?
    /// The intent chain generation the outstanding fire belongs to.
    /// A continuation is lawful only while that SAME chain is still
    /// alive: the gesture ending, a reversal out of the zone, occlusion
    /// or leaving all end it, and the continuation decision carries the
    /// liveness verdict as an input (§8.3: 停手、反向滑远不续).
    private var firedChain: Int?
    /// Manual fires latch STICKY: the button is explicit user intent,
    /// there is no input generation for a gesture to "take over" —
    /// only the cursor advancing or a revision change frees it (§8.3:
    /// 手动与自动共游标,手动页不经手势重发). Automatic latches clear
    /// per input chain (有效新手势接手旧登记).
    private var firedManual = false
    /// Generation counter of intent chains. `chainStarted` increments
    /// it — a stopped and restarted gesture is a NEW chain whose
    /// continuation budget is fresh, while never laundering the latch
    /// of a cursor already answered. Read-only outside: the send-time
    /// input validator binds a registered demand to the exact chain
    /// generation its fire was decided in.
    public private(set) var chainGeneration = 0
    /// Continuation pages fired for the current intent chain (cap 2).
    /// The budget belongs to the gesture: neither layout noise nor
    /// movement toward the newer end resets it — only a page that adds
    /// display rows, or the manual button.
    public private(set) var continuationsUsed = 0
    /// The chain's continuation budget is exhausted: every further
    /// automatic fire — movement-triggered or continuation — is
    /// suppressed until content lands or the button is pressed. Same-
    /// inertia movement after the third empty landing must never fire
    /// a fourth page (§8.3 audit).
    private var chainExhausted = false
    /// Total automatic fires — diagnostics and tests.
    public private(set) var fireCount = 0

    public init() {}

    private mutating func fire(_ cursor: UInt64, revision: Int) -> Decision {
        firedCursor = cursor
        firedRevision = revision
        firedChain = chainGeneration
        firedManual = false
        fireCount += 1
        return .fire(cursor: cursor)
    }

    /// A new intent chain begins: a fresh drag after a stop, VoiceOver
    /// focus entering the rows, or the manual button. The folded-page
    /// continuation budget is scoped to the chain (§8.3: 按实际手势
    /// 生命周期); starting a new chain resets it — while a chain that
    /// merely EXHAUSTED its budget keeps the exhaustion latch until
    /// content lands or the chain ends and another begins.
    public mutating func chainStarted() {
        chainGeneration += 1
        continuationsUsed = 0
        chainExhausted = false
        // A new input generation never inherits the previous one's
        // outstanding-fire latch: a fire that was only ever a
        // not-yet-sent registration is dead with its input, and a valid
        // newer input takes the cursor over (有效新手势接手
        // 旧登记). A genuinely DISPATCHED read still blocks duplicates
        // — the environment's in-flight truth, not this latch. The
        // MANUAL latch is sticky: the button's intent is not a chain
        // anything takes over.
        if !firedManual {
            firedCursor = nil
            firedRevision = nil
            firedChain = nil
        }
    }

    /// A movement toward the older end the view classified as USER
    /// INTENT (drag/momentum/VoiceOver scroll or VoiceOver focus move —
    /// never our own writes, never layout settling). `distance` is the
    /// viewport top's distance to the loaded content top in points;
    /// `viewportHeight` the visible height.
    public mutating func intentMovement(
        distance: Double, viewportHeight: Double, env: Environment
    ) -> Decision {
        // A revision change invalidates the fire latch: the in-flight
        // page it tracked is dead, so the cursor is free again.
        if firedRevision != env.windowRevision {
            firedCursor = nil
            firedRevision = nil
            firedChain = nil
        }
        guard env.visible, !env.historyFailed else { return .none }
        guard distance <= viewportHeight else { return .none }
        guard env.hasMore, let cursor = env.cursor else {
            continuationsUsed = 0
            return .none
        }
        if chainExhausted {
            // The chain ended at its continuation cap: reaching the
            // earliest is the button's job, never another automatic
            // fire — however long the same inertia keeps moving.
            return .none
        }
        if env.cursorInFlight {
            // A dispatched read for this cursor is on the wire —
            // single-cursor single-flight across every input
            // generation, manual and automatic alike.
            return .none
        }
        if firedCursor == cursor, firedManual {
            // The manual latch is sticky — explicit button intent is
            // not a gesture chain anything can take over; only the
            // cursor advancing or a revision change frees it.
            return .none
        }
        if firedCursor == cursor, firedChain == chainGeneration,
           env.cursorOutstanding {
            // The SAME chain already fired this cursor and the demand
            // is still live truth — a latch WITHOUT the model's
            // outstanding truth is a cancelled-never-sent demand, and
            // a fire of an ENDED chain carries nothing forward.
            return .none
        }
        return fire(cursor, revision: env.windowRevision)
    }

    /// The oldest-end cursor changed. `rowsAdded` is the display-row
    /// count delta the applying page produced (0 for a fully folded
    /// page); `distance`/`viewportHeight` measured after the apply at
    /// decision time; `chainActive` is the view's verdict whether the
    /// exact intent chain the fire belonged to is still alive (gesture
    /// still ongoing / VO focus still moving toward older / the manual
    /// chain unreversed).
    /// Returns a continuation fire when the page added no display rows,
    /// the viewport is still within one screen of the loaded top, the
    /// chain is alive, and the per-intent budget (2) is not exhausted.
    public mutating func cursorAdvanced(
        rowsAdded: Int, distance: Double, viewportHeight: Double,
        chainActive: Bool,
        env: Environment
    ) -> Decision {
        // The latch resolves: either the fired page just landed or the
        // window invalidated mid-flight. A continuation is only legal
        // in the first case — a fire must have been outstanding AND the
        // window must be the exact one it was dispatched into.
        // Content arriving ends the chain FIRST — the landing page may
        // be button-driven (the machine never latched it), and a page
        // with display rows ALWAYS resets the folded-chain budget for
        // the next folded region the user reaches.
        if rowsAdded > 0 {
            continuationsUsed = 0
            chainExhausted = false
        }
        let fireOutstanding = firedCursor != nil
            && firedRevision == env.windowRevision
        let sameLiveChain = firedChain == chainGeneration && chainActive
        let wasManual = firedManual
        firedCursor = nil
        firedRevision = nil
        firedChain = nil
        firedManual = false
        guard fireOutstanding else {
            return .none
        }
        // §8.3: a chain that already ENDED — the gesture stopped, the
        // user reversed out of the zone, occlusion, leaving — never
        // continues, even when the folded page lands inside the zone.
        // The reverse must hold for VoiceOver: sustained toward-older
        // focus movement keeps its chain alive across the landing.
        guard sameLiveChain else { return .none }
        guard !wasManual else {
            // The button itself is the folded-region walker: a manual
            // page never auto-continues (§4 按钮总能到最早).
            return .none
        }
        guard env.visible, !env.historyFailed else { return .none }
        guard rowsAdded == 0 else { return .none }
        guard env.hasMore, let cursor = env.cursor else { return .none }
        guard distance <= viewportHeight else {
            return .none
        }
        guard continuationsUsed < 2 else {
            // Cap hit: latch the exhaustion — the latch the blocked
            // continuation would have owned never exists, so without
            // this the next movement fires a fourth page into the same
            // chain (§8.3 counterexample).
            chainExhausted = true
            return .none
        }
        continuationsUsed += 1
        return fire(cursor, revision: env.windowRevision)
    }

    /// The manual load-more / retry button: a deliberate user request
    /// that latches its cursor in the machine exactly like an automatic
    /// fire — the button and the gesture share ONE in-flight cursor
    /// (§8.3: 手动与自动共用同一个在途游标), and the landing resolves
    /// the latch through the same `cursorAdvanced`. A manual page never
    /// AUTO-continues: the button is itself the folded-region walker
    /// (§4: 按钮总能到最早), so the fire carries no chain and
    /// `cursorAdvanced` can never continue it. The continuation budget
    /// resets — whatever chain follows starts fresh.
    public mutating func manualFire(cursor: UInt64?, revision: Int) {
        continuationsUsed = 0
        chainExhausted = false
        if let cursor {
            firedCursor = cursor
            firedRevision = revision
            firedChain = nil
            firedManual = true
        }
    }

    /// The not-yet-dispatched demand for the latched cursor was
    /// cancelled (occlusion/leaving): the cursor was never actually
    /// requested, so the latch must not block a re-fire once the
    /// surface uncovers and the user scrolls again (§8.3: 离开/遮挡
    /// 取消未发且揭开可再发). The view calls this ONLY when the model
    /// reports an unsent demand really was cancelled — a dispatched,
    /// in-flight read keeps its latch. The folded-chain budget is
    /// untouched: the chain belongs to the intent, not the demand.
    public mutating func demandCancelled() {
        firedCursor = nil
        firedRevision = nil
        firedChain = nil
    }

    /// The cursor changed WITHOUT the machine's page in flight having
    /// landed (newest replacement, undo rewrite): any latch is void.
    /// Production wires this at the revision-break boundary (window
    /// revision bump) — the in-flight page the latch tracks is dead.
    public mutating func windowReplaced() {
        firedCursor = nil
        firedRevision = nil
        firedChain = nil
        continuationsUsed = 0
        chainExhausted = false
    }

    /// Test/introspection: whether a fire for `cursor` is currently
    /// latched (in flight or failed, blocking duplicates).
    public func isLatched(_ cursor: UInt64) -> Bool {
        firedCursor == cursor
    }
}

/// 前插保位的锚定行定位 (§4 保位): the anchor is the key of the first
/// visible row. Tool groups change their key when a cross-page prepend
/// rebuilds the group (`g:<firstMemberKey>`), so the exact key lookup
/// fails even though the very row the user was reading survives inside
/// the new group. Resolution order: exact top-level key, then the group
/// whose MEMBER rows carry the key — the restored anchor is the group's
/// new key, never a guess by index or text.
public enum ChatAnchorResolve {

    /// The top-level display-row key that renders `key` after a
    /// mutation — the key itself, or the group containing it. A key
    /// that IS a tool group's (`g:<firstMemberKey>`) resolves through
    /// its members too: a prepend can rebuild the group around an
    /// earlier member (`g:t2` → `g:t1`), and the anchored group is the
    /// one still rendering that first member.
    public static func topLevelKey(
        for key: String, in rows: [RowsReducer.DisplayRow]
    ) -> String? {
        for row in rows {
            if row.key == key { return row.key }
            if case let .toolGroup(groupKey, _, members) = row {
                if members.contains(where: { $0.key == key }) {
                    return groupKey
                }
                if key.hasPrefix("g:"),
                   members.contains(where: { key == "g:" + $0.key }) {
                    return groupKey
                }
            }
        }
        return nil
    }

    /// Whether `newRows` still shows the row `key` belonged to — by
    /// identity only, never by text or position.
    public static func survives(
        _ key: String, in rows: [RowsReducer.DisplayRow]
    ) -> Bool {
        topLevelKey(for: key, in: rows) != nil
    }
}

/// VoiceOver focus movement as browsing intent (§4): only movement
/// TOWARD OLDER rows counts, only between two rows both measured in
/// the current display order, and never for the first focus landing —
/// a first focus is a position, not a movement (§8.3: VO 首次、朝新、
/// 未测量不得触发,VO 朝旧滚动/焦点可以).
public enum VoiceOverFocusIntent {
    /// The key of a focus movement toward older rows, or nil when the
    /// transition is not browsing-older intent.
    public static func movement(
        from previous: String?, to current: String?,
        order: [String: Int]
    ) -> String? {
        guard let current, let previous, previous != current,
              let previousIndex = order[previous],
              let index = order[current],
              index < previousIndex else { return nil }
        return current
    }
}


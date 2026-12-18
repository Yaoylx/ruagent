import Foundation
import SwiftUI

/// 聊天上翻滚动桥的生产语义 (iphone-loading-design-20261203 §4/§8.3b)。
///
/// 实际滚动测量 + 输入所有权,三段彻底分离:
///
/// - **输入**:pan 生命周期、VoiceOver 分页动作、VoiceOver 焦点落行、
///   遮挡 — 各自走自己的真实通道。每次离散输入推进本 mount 的
///   `inputGeneration`;自动登记携带不可变身份 `OlderInputTicket`
///   (mount token 对象 + 代号 + 种类),模型在登记、派发与到线三处
///   复核同一个 mount 的同一个代号,无 ticket/validator 的自动需求
///   一律不发(模型侧已随 037d3c6 落地)。
/// - **测量**:真实挂载的行/展开成员测量视图按稳定键弱注册。采样
///   跟随实际显示刷新,只在有在途输入、待发/在途游标或首开未就位
///   时运行;其余时刻休眠,由真实布局/范围/挂载事件短暂唤醒,
///   静止即卸载。
/// - **执行**:程序写入、VoiceOver 转发、离屏粗定位。程序写入与
///   自身布局绝不伪装成输入 — 写回合的测量直接覆盖基线,不做分类。
///
/// 帧内归因(帧内归因):每一次显示刷新是一帧。同一帧内,选两次
/// 采样都在视口的同一可见身份(优先覆盖视口上缘者,其次最近
/// 相交者),其文档位移是该帧布局对视口的位移;净浏览移动 =
/// raw offset 位移 − 该行位移。translation 每帧消费一次:手指
/// 在本帧真动过,净移动才算手指的;零 raw、零 net 或缺共同
/// 可见身份的帧同样推进基线并消费 translation,绝不把上一帧
/// 的手指证据借给下一帧,也绝不把单独的布局位移当作拖动。
///
/// 输入所有权(输入所有权):新 pan 开始、遮挡、反向出区都作废旧
/// 动作的进度 — 换代同时清掉 VoiceOver 动作与惯性方向;只有
/// 本代真实输入能唤醒归因。缺少来源证据(无共同可见身份)的
/// 移动是噪声:不作废、不发送,未发游标保留,同一动作的下一
/// 实测进度再判。
///
/// 锚恢复(锚恢复):捕获优先取覆盖视口上缘的最精确真实身份
/// (展开成员比其组更矮,自然胜出),其次最近相交者。校正由
/// 挂载、相关布局与有效 maxOffset 变化驱动:成员实测位置每帧
/// 重定价,夹住时按 maxOffset 的实际增长重试,相同的旧读数
/// 不构成完成证据 — 完成要求捕获后至少一笔真实写入且读回
/// 到位。无变化时采样休眠。读者接手(任何方向的真实输入)
/// 立即永久放手。
/// The retained anchor's row/member identity as an observable value —
/// assigned exactly at capture, replacement and handback, read by the
/// transcript rows to decide whether the one chatDoc position reporter
/// installs. Never geometry, never per-frame.
@MainActor @Observable final class RetainedAnchorIdentity {
    var key: String?
}

@MainActor final class ChatScrollController {

    // MARK: - IO: measurement + execution + live native truth

    struct Geometry: Equatable {
        var offset: Double
        var viewportHeight: Double
        var documentHeight: Double
        var maxOffset: Double
    }

    /// One measurement pass's row geometry, keyed by stable row/member
    /// identity, in the same coordinate system as `Geometry.offset`.
    struct RowMeasurement: Equatable {
        var minY: Double
        var maxY: Double
    }

    @MainActor protocol IO: AnyObject {
        /// Live native input truth, read at the instant of the call.
        var liveDragging: Bool { get }
        var liveDecelerating: Bool { get }
        /// Scroll geometry at the instant of the call.
        func measure() -> Geometry
        /// The mounted rows' document geometry at the instant of the
        /// call — ONLY actually mounted measurement views answer.
        func measureRows() -> [String: RowMeasurement]
        /// Engage/disengage the display-refresh sampling loop.
        func setSamplingActive(_ active: Bool)
        /// One exact programmatic write. Its measurement effect is
        /// bookkeeping, never input.
        func writeOffset(_ offset: Double)
        /// Forward one VoiceOver scroll action to the platform's own
        /// paging — the native Bool result, exactly one call.
        func performNativeScroll(_ edge: ChatScrollEdge) -> Bool
    }

    enum ChatScrollEdge {
        case top, bottom, leading, trailing
    }

    /// The measurement/execution binding. Sampling start/stop is bound
    /// to the ACTUAL IO lifecycle: assigning or re-binding re-issues
    /// the loop state on the new object and pulls a measurement
    /// baseline synchronously, so visible→attach and attach→visible
    /// orderings behave identically.
    var io: IO? {
        didSet {
            guard io !== oldValue else { return }
            oldValue?.setSamplingActive(false)
            syncSampling()
            if io != nil {
                displayRefresh()
                maintainInitialPin()
            }
        }
    }

    weak var model: AppModel?
    var sessionId: String?

    var policy = ScrollPolicy()

    // MARK: input truth — the immutable ticket identity

    private(set) var inputGeneration = 0
    enum InputKind: Sendable { case touch, voScroll, voFocus }
    private(set) var currentInputKind: InputKind = .touch
    private(set) var fireGeneration: Int?
    /// True only inside the synchronous call stack of `evaluate`.
    private var inFireEvaluation = false

    // MARK: pan / inertia state

    private(set) var panActive = false
    private var latestTranslation: Double = 0
    private var inertiaDirection: Double = 0
    /// Cumulative translation consumed by the attribution so far;
    /// EVERY measurement pass diffs and consumes it — finger evidence
    /// never carries across frames (帧内归因).
    private var translationConsumed: Double = 0

    // MARK: VoiceOver scroll-action state

    /// The accepted paging action. Ends on EXPLICIT evidence alone:
    /// contrary net movement, a newer input, occlusion — never on
    /// completion and never on noise (missing measurement evidence
    /// neither authorizes nor voids).
    struct VOAction {
        /// -1 toward older, +1 toward newer, 0 horizontal.
        var direction: Double
    }
    private(set) var voAction: VOAction?

    // MARK: measurement state

    struct Sample {
        var geometry: Geometry
        var rows: [String: RowMeasurement]
        var dragging: Bool
        var decelerating: Bool
    }
    private(set) var lastSample: Sample?
    /// A rows key-stream mutation happened since the last sample: the
    /// document was rebuilt, so cross-frame position comparison cannot
    /// attribute the transition — the frame advances the baseline
    /// without classification, exactly like any unattributable frame
    ///.
    private var mutationSinceLastSample = false
    private var quietSamples = 0
    private var samplingEngaged = false
    private var lastSampleDecelerating = false
    private var lastSampleDragging = false

    // MARK: prefetch machine + continuation

    var machine = OlderPrefetch()
    var rowCountAtFire: Int?
    var liveRowCount = 0
    var liveVisible = true

    // MARK: anchor capture / correction / visibility

    struct AnchorCapture {
        var key: String
        var screenY: Double
        /// The member's document position at capture time. Settlement
        /// requires evidence the post-prepend layout actually happened
        /// — a real correction write OR a changed measured position —
        /// because identical stale readings prove nothing, and a
        /// correction whose needed write is a no-op must still settle
        /// once the layout truth arrives.
        var minYAtCapture: Double
    }
    private(set) var prependCapture: AnchorCapture?
    /// The one published fact about the retained anchor: its row/member
    /// identity, assigned exactly at capture, replacement and handback.
    /// SwiftUI observes ONLY this box, so the single position reporter
    /// installs and uninstalls with zero other view invalidation — no
    /// per-frame geometry, and no other controller state is observable.
    let retainedAnchor = RetainedAnchorIdentity()
    /// The correction target most recently written. The capture itself
    /// is RETAINED after the correction settles — the member and its
    /// captured screen position stay authoritative, so a later real
    /// geometry change (row re-layout, effective range/viewport move)
    /// re-prices the target against the member's CURRENT measured
    /// position.
    private(set) var correctionTarget: Double?
    /// True once a real write since capture read back at target —
    /// identical stale readings never settle (锚恢复). A settled
    /// correction lets the measurement loop sleep; only real wake
    /// events re-measure it.
    private(set) var correctionSettled = false
    /// Writes that actually moved the offset since the capture.
    private var realCorrectionWrites = 0
    /// The effective maxOffset at the last correction write: a write
    /// clamped by the temporary end retries once the range really
    /// grows (锚恢复: 有效 maxOffset 变化).
    private var maxOffsetAtCorrectionWrite: Double = 0
    private(set) var reacquireAttempted = false
    var pendingAnchorKey: String?
    var scrollToRow: ((String) -> Void)?
    var firstRowKey: String?
    private(set) var initialPinCancelled = false
    private(set) var lastFocusRowKey: String?
    var expansionMemory = GroupExpansionMemory()
    let validatorToken = AppModel.TranscriptSurfaceToken()
    var currentRows: [RowsReducer.DisplayRow]?
    private var lastPosition: Binding<String?>?
    /// Row key -> task id, installed per tracked delegation row at
    /// render time; the visibility pass resolves measured frames
    /// through this map alone.
    var workerTaskByRowKey: [String: String] = [:]
    /// Row key -> the registration view that installed the current
    /// claim. Same-key cell reuse can carry the same task id, so the
    /// owner identity — not the task id — arbitrates release.
    private var workerRegistrationOwnerByRowKey: [String: ObjectIdentifier] = [:]

    /// Installs one registration view's row claim and wakes the
    /// measurement cadence. A newer claim for the same key replaces
    /// both the published task mapping and the owner in one pass.
    func workerVisibilityRegister(key: String, taskId: String, owner: AnyObject) {
        workerRegistrationOwnerByRowKey[key] = ObjectIdentifier(owner)
        workerTaskByRowKey[key] = taskId
        workerVisibilityKick()
    }

    /// Releases exactly the claim owned by this registration view.
    /// An older reused view cannot remove a newer same-key/same-task
    /// registration because the owner identities differ.
    func workerVisibilityUnregister(key: String, taskId: String, owner: AnyObject) {
        guard workerRegistrationOwnerByRowKey[key] == ObjectIdentifier(owner),
              workerTaskByRowKey[key] == taskId else { return }
        workerRegistrationOwnerByRowKey.removeValue(forKey: key)
        workerTaskByRowKey.removeValue(forKey: key)
        workerVisibilityKick()
    }

    /// The batched application of ONE measurement truth. Inside the
    /// sampling cadence this consumes the sample's own rows/geometry
    /// reads — never a second full read of all rows per sample. Hidden
    /// rows are unmounted and absent from the registry; zero-area
    /// frames carry no visibility and exclude themselves. Pairs go out
    /// in stable document visual order, exact position ties broken by
    /// row key, and the application is scoped to this mount's surface
    /// token so a replaced or hidden surface never writes.
    func workerVisibilityApply(geometry: Geometry, frames: [String: RowMeasurement]) {
        guard let model, let sessionId else { return }
        guard liveVisible else { return }
        let top = geometry.offset
        let bottom = geometry.offset + geometry.viewportHeight
        var visibleRows: [(key: String, taskId: String, minY: Double)] = []
        for (key, frame) in frames
        where frame.maxY > frame.minY && frame.maxY > top && frame.minY < bottom {
            if let taskId = workerTaskByRowKey[key] {
                visibleRows.append((key, taskId, frame.minY))
            }
        }
        visibleRows.sort { lhs, rhs in
            if lhs.minY != rhs.minY { return lhs.minY < rhs.minY }
            return lhs.key < rhs.key
        }
        model.workerCardsApplyVisibility(sessionId: sessionId,
                                         token: validatorToken,
                                         pairs: visibleRows.map { ($0.key, $0.taskId) })
    }

    /// Visibility transitions outside the measurement cadence (initial
    /// mount/layout settle, unocclusion, claim removal): engage the
    /// existing sampling loop — the next sample's own rows/geometry
    /// reads are the single measurement truth, never a second pass.
    func workerVisibilityKick() {
        quietSamples = 0
        engageSampling()
    }

    init() {}

    // MARK: - INPUT events

    func inputBegan() {
        panActive = true
        inertiaDirection = 0
        latestTranslation = 0
        translationConsumed = 0
        initialPinCancelled = true
        inputGeneration += 1
        currentInputKind = .touch
        machine.chainStarted()
        // A new pan voids the previous act's progress wholesale —
        // including any accepted VoiceOver paging action still
        // measuring.
        voAction = nil
        // The observable boundary of the new act: actual geometry and
        // row positions AT THIS INSTANT. Anything that moved before
        // the touch began — including offset changes arriving just
        // ahead of `.began` — belongs to no input and is absorbed
        // here, never attributed to the new finger.
        if let io {
            lastSample = Sample(geometry: io.measure(), rows: io.measureRows(),
                                dragging: true, decelerating: false)
        }
        quietSamples = 0
        updateSampling()
    }

    func inputChanged(translation: Double) {
        if translation != latestTranslation {
            inertiaDirection = translation > latestTranslation ? -1 : 1
        }
        latestTranslation = translation
        // Any real new finger movement terminates the pending anchor
        // correction AT ENTRY — the capture is handed back permanently
        //.
        if translation != 0, prependCapture != nil {
            releaseAnchor()
        }
        updateSampling()
    }

    func inputEnded() {
        panActive = false
        updateSampling()
    }

    /// The anchor is handed back ONLY by real new input, occlusion,
    /// tail-following or a newer capture.
    private func releaseAnchor() {
        prependCapture = nil
        retainedAnchor.key = nil
        pendingAnchorKey = nil
        correctionTarget = nil
        correctionSettled = false
    }

    private func endBrowsingInput() {
        releaseAnchor()
        voAction = nil
        inertiaDirection = 0
    }

    func visibilityChanged(_ visible: Bool) {
        liveVisible = visible
        if visible {
            maintainInitialPin()
        } else {
            // Occlusion voids the current act's ownership whole: the
            // VoiceOver action, the inertia direction and the pending
            // anchor all die with the surface; nothing of this input
            // generation may re-fire after uncovering (输入所有权).
            inputGeneration += 1
            machine.chainStarted()
            panActive = false
            endBrowsingInput()
        }
        updateSampling()
    }

    /// One VoiceOver scroll action, forwarded to the platform exactly
    /// once. Geometry is measured immediately BEFORE and synchronously
    /// AFTER the native call: the synchronous progress of an accepted
    /// action commits exactly once as this action's own movement;
    /// rejection discards everything.
    @discardableResult
    func voiceOverScrollAction(_ edge: ChatScrollEdge) -> Bool {
        inputGeneration += 1
        currentInputKind = .voScroll
        machine.chainStarted()
        initialPinCancelled = true
        endBrowsingInput()
        guard let io else { return false }
        let beforeGeometry = io.measure()
        let beforeRows = io.measureRows()
        let accepted = io.performNativeScroll(edge)
        let afterGeometry = io.measure()
        let afterRows = io.measureRows()
        if !accepted {
            lastSample = Sample(geometry: afterGeometry, rows: afterRows,
                                dragging: false, decelerating: false)
            updateSampling()
            return false
        }
        switch edge {
        case .top: voAction = VOAction(direction: -1)
        case .bottom: voAction = VOAction(direction: 1)
        case .leading, .trailing: voAction = VOAction(direction: 0)
        }
        let dy = afterGeometry.offset - beforeGeometry.offset
        if abs(dy) > 0.5 {
            if let displacement = layoutDisplacement(before: (beforeGeometry, beforeRows),
                                                     after: (afterGeometry, afterRows)) {
                // The same geometric comparison the display-refresh
                // frames use: layout displacement plus exactly the
                // forced clamp component are never input (闭合条件 §1).
                let net = netInputMovement(before: beforeGeometry,
                                           after: afterGeometry,
                                           displacement: displacement)
                if abs(net) > 0.5 {
                    classifyMovement(net: net, translationDelta: 0,
                                     dragging: false, decelerating: false)
                }
            }
        }
        lastSample = Sample(geometry: afterGeometry, rows: afterRows,
                            dragging: false, decelerating: false)
        // Progress of this action is expected: engage measurement.
        quietSamples = 0
        engageSampling()
        return true
    }

    /// VoiceOver focus landing changed. EVERY landing change is a new
    /// input identity. Movement between rows carries browsing intent
    /// only when a valid viewport already exists — a focus callback
    /// arriving before the surface ever attached has no usable
    /// geometry and must not manufacture distance zero (输入所有权).
    func voiceOverFocusChanged(to key: String?, order: [String: Int]) {
        let previous = lastFocusRowKey
        guard previous != key else { return }
        lastFocusRowKey = key
        inputGeneration += 1
        currentInputKind = .voFocus
        machine.chainStarted()
        initialPinCancelled = true
        voAction = nil
        inertiaDirection = 0
        // A browsing focus that has actually moved onto ANOTHER
        // display row takes over the reading position: the retained
        // prepend anchor is handed back immediately, exactly like a
        // finger taking over — later re-layout must never drag this
        // focus off the screen (闭合条件 §2).
        if let key, let capture = prependCapture,
           key != capture.key {
            let transfer: Bool
            if let rows = currentRows,
               let focusTop = ChatAnchorResolve.topLevelKey(for: key, in: rows),
               let anchorTop = ChatAnchorResolve.topLevelKey(for: capture.key, in: rows) {
                transfer = focusTop != anchorTop
            } else {
                transfer = true
            }
            if transfer { releaseAnchor() }
        }
        guard let key, let previous,
              order[previous] != nil, order[key] != nil,
              VoiceOverFocusIntent.movement(from: previous, to: key,
                                            order: order) != nil else {
            updateSampling()
            return
        }
        guard let geometry = io?.measure(), geometry.viewportHeight > 1,
              geometry.documentHeight > 0 else {
            updateSampling()
            return
        }
        let decision = machine.intentMovement(
            distance: geometry.offset, viewportHeight: geometry.viewportHeight,
            env: prefetchEnv())
        evaluate(decision)
        updateSampling()
    }

    // MARK: - measurement stream (display-refresh pull)

    /// The display-refresh hook: exactly one measurement pass per
    /// actual layout/display refresh while the loop is engaged.
    func displayRefresh() {
        guard let io else { return }
        sample(io: io)
    }

    /// The content offset changed while the loop may be disengaged.
    /// Live input ownership (touch pan/inertia or a VoiceOver action)
    /// re-engages measurement for the next real refresh; anything
    /// else is noise absorbed into the baseline at the next pass.
    func offsetChangedExternally() {
        guard !samplingEngaged else { return }
        // Delegation cards keep the offset measured even when the
        // scroll is not pan-owned: programmatic moves still carry
        // visibility truth for mounted rows.
        let owned = panActive || voAction != nil
            || (io?.liveDragging ?? false) || (io?.liveDecelerating ?? false)
            || !workerTaskByRowKey.isEmpty
        if owned {
            quietSamples = 0
            engageSampling()
        }
    }

    /// The retained anchor member's document position really changed
    /// — reported through the SwiftUI chatDoc coordinate reporter
    /// attached to exactly this one row/member. This is the precise
    /// "re-measure" wake: ancestor-only moves, height refinements and
    /// equal-total-height rearrangements all land here, and only here
    /// when nothing else changed (闭合条件 §3).
    func retainedAnchorMoved() {
        guard prependCapture != nil else { return }
        quietSamples = 0
        engageSampling()
    }

    /// Real layout/geometry truth changed — rows mounted or resized,
    /// the document grew, the effective scrollable range moved. This
    /// is the wake event for sleeping anchor corrections and the cold
    /// open pin: a short measurement engagement re-reads the world,
    /// reprices the correction and settles back to sleep when nothing
    /// further changes (锚恢复: 等待/唤醒接在挂载、相关布局或范围
    /// 变化上,静止可休眠).
    func layoutGeometryChanged() {
        quietSamples = 0
        if initialPinCancelled == false { maintainInitialPin() }
        engageSampling()
    }

    private func engageSampling() {
        samplingEngaged = true
        io?.setSamplingActive(true)
    }

    private func disengageSampling() {
        samplingEngaged = false
        io?.setSamplingActive(false)
    }

    /// Re-issue the loop state on the CURRENT io — the display link
    /// belongs to the actual binding, never to stale engagement memory.
    private func syncSampling() {
        io?.setSamplingActive(samplingEngaged)
    }

    /// The IO implementation (re-)established its underlying native
    /// binding — initial attach or a re-attach to a scroll view. The
    /// loop state is re-issued on the live binding and the measurement
    /// baseline is pulled synchronously, so whichever of visibility
    /// and attach arrives first, the surface ends up identically
    /// pinned and measurable.
    func ioBindingReady() {
        syncSampling()
        displayRefresh()
        maintainInitialPin()
    }

    private func sample(io: IO) {
        let geometry = io.measure()
        let rows = io.measureRows()
        let dragging = io.liveDragging
        let decelerating = io.liveDecelerating
        let current = Sample(geometry: geometry, rows: rows,
                             dragging: dragging, decelerating: decelerating)
        defer {
            lastSample = current
            mutationSinceLastSample = false
            lastSampleDragging = dragging
            lastSampleDecelerating = decelerating
            // The sample IS the batching boundary: visibility applies
            // once per measurement pass from this pass's own reads.
            workerVisibilityApply(geometry: geometry, frames: rows)
            updateSampling()
        }
        // The cold-open pin rides every measurement pass: the first
        // time a real scrollable range exists, the surface follows it
        // to the bottom — once (首开).
        maintainInitialPin(geometry: geometry)
        guard let previous = lastSample else {
            quietSamples = 0
            translationConsumed = latestTranslation
            anchorMaintenance(current)
            return
        }
        let dy = geometry.offset - previous.geometry.offset
        // translation is consumed EVERY pass — including zero-movement
        // and noise passes — so finger evidence never leaks into a
        // later frame (帧内归因).
        let translationDelta = latestTranslation - translationConsumed
        translationConsumed = latestTranslation
        let rawMoved = abs(dy) > 0.5
        if mutationSinceLastSample, rawMoved {
            // The document rebuild frame itself: positions across it
            // are not the same physical locations. Advance the
            // baseline without classification.
            quietSamples = 0
            anchorMaintenance(current)
            return
        }
        guard let displacement = layoutDisplacement(
            before: (previous.geometry, previous.rows),
            after: (geometry, rows)) else {
            // No same-visible identity across the two samples: the
            // movement is unattributable noise — never authorized by
            // finger evidence alone, since a rebuilt key stream makes
            // the whole frame incomparable. It neither authorizes nor
            // voids anything: the undelivered cursor survives, and if
            // the finger is still down the NEXT comparable frame
            // decides.
            if rawMoved { quietSamples = 0 } else { quietSamples += 1 }
            anchorMaintenance(current)
            return
        }
        let net = netInputMovement(before: previous.geometry,
                                   after: geometry,
                                   displacement: displacement)
        if !rawMoved && abs(displacement) < 0.5 {
            quietSamples += 1
            anchorMaintenance(current)
            return
        }
        quietSamples = 0
        guard abs(net) > 0.5 else {
            // Exactly at the no-input reference: nothing happened —
            // no send, no reversal, no voiding.
            anchorMaintenance(current)
            return
        }
        classifyMovement(net: net, translationDelta: translationDelta,
                         dragging: dragging || panActive, decelerating: decelerating)
        anchorMaintenance(current)
    }

    /// The ONE geometric comparison shared by display-refresh frames
    /// and synchronous VoiceOver paging returns. The no-input
    /// reference is where the OLD offset would rest after the
    /// measured same-row layout displacement, clamped into the NEW
    /// legal range — only the actually forced clamp component is
    /// subtracted; ordinary elasticity within the range subtracts
    /// nothing beyond the displacement itself.
    private func netInputMovement(before: Geometry, after: Geometry,
                                  displacement: Double) -> Double {
        let projected = before.offset + displacement
        let reference = min(max(0, projected), after.maxOffset)
        return after.offset - reference
    }

    /// Same-visible-row document displacement across one frame:
    /// prefer the identity covering the viewport top edge in BOTH
    /// samples (the most precise covering frame — a member inside its
    /// group); fall back to the identity intersecting the viewport in
    /// both samples nearest its top. `nil` means no same-visible
    /// identity exists — the frame is unattributable.
    private func layoutDisplacement(
        before: (geometry: Geometry, rows: [String: RowMeasurement]),
        after: (geometry: Geometry, rows: [String: RowMeasurement])
    ) -> Double? {
        func coversTop(_ frame: RowMeasurement, _ geometry: Geometry) -> Bool {
            frame.minY <= geometry.offset && frame.maxY > geometry.offset
        }
        func intersectsViewport(_ frame: RowMeasurement, _ geometry: Geometry) -> Bool {
            frame.minY < geometry.offset + geometry.viewportHeight
                && frame.maxY > geometry.offset
        }
        var covering: (key: String, height: Double)?
        var intersecting: (key: String, distance: Double)?
        for (key, now) in after.rows {
            guard let then = before.rows[key] else { continue }
            if coversTop(now, after.geometry), coversTop(then, before.geometry) {
                let height = now.maxY - now.minY
                if covering == nil || height < covering!.height {
                    covering = (key, height)
                }
                continue
            }
            if intersectsViewport(now, after.geometry),
               intersectsViewport(then, before.geometry) {
                let distance = abs(now.minY - after.geometry.offset)
                if intersecting == nil || distance < intersecting!.distance {
                    intersecting = (key, distance)
                }
            }
        }
        guard let key = covering?.key ?? intersecting?.key,
              let now = after.rows[key], let then = before.rows[key] else {
            return nil
        }
        return now.minY - then.minY
    }

    // MARK: pass classification — the single input decision point

    /// The ONE input classification point. `net` is this frame's
    /// browsing movement in points, negative toward the older end,
    /// already net of the same-visible-row layout displacement.
    private func classifyMovement(net: Double, translationDelta: Double,
                                  dragging: Bool, decelerating: Bool) {
        var inputMovement: Double = 0

        if dragging {
            // Pan phase: the finger must have moved IN THIS FRAME and
            // the browsing direction must agree. Finger translation
            // increases downward (toward the older end) while the
            // viewport offset decreases — agreement means opposite
            // signs. Layout displacement is already subtracted within
            // this same frame, never double-counted and never borrowed
            // across frames (帧内归因).
            if abs(translationDelta) > 0.5, translationDelta * net < 0 {
                inputMovement = net
            }
        } else if let action = voAction, action.direction != 0 {
            let consistent = action.direction * net
            if consistent < -0.5 {
                // Measured movement AGAINST the action's direction is
                // explicit reversal evidence: the act dies.
                voAction = nil
                inputGeneration += 1
                machine.chainStarted()
                endBrowsingInput()
                return
            }
            if consistent > 0.5 {
                inputMovement = net
            }
        } else if decelerating, inertiaDirection != 0 {
            if inertiaDirection * net > 0.5 {
                inputMovement = net
            }
        }

        guard abs(inputMovement) > 0.5 else { return }

        initialPinCancelled = true
        // Real user movement in EITHER direction retires the pending
        // anchor correction permanently — the reader has taken over.
        if prependCapture != nil || correctionTarget != nil {
            releaseAnchor()
        }
        if inputMovement < 0 {
            policy.userDraggedTowardOlder()
        }

        let measured = io?.measure().offset ?? 0
        if inputMovement < 0 {
            guard measured <= viewport() else { return }
            let decision = machine.intentMovement(
                distance: measured, viewportHeight: viewport(),
                env: prefetchEnv())
            evaluate(decision)
        } else if measured > viewport() {
            // Measured reversal out of the trigger zone voids the act.
            inputGeneration += 1
            machine.chainStarted()
            endBrowsingInput()
        }
    }

    // MARK: - content mutations

    /// The rows key-stream changed (a prepend, undo, replacement). The
    /// capture reads the LAST measurement pass — document positions of
    /// actually mounted rows.
    func rowsMutated(rows: [RowsReducer.DisplayRow], position: Binding<String?>) {
        lastPosition = position
        let head = rows.first?.key
        if firstRowKey == nil {
            firstRowKey = head
            return
        }
        guard head != firstRowKey else { return }
        firstRowKey = head
        mutationSinceLastSample = true
        reacquireAttempted = false
        captureAnchor(rows: rows)
        // The capture's correction is driven by real layout passes —
        // engage briefly; the pass sequence settles back to sleep on
        // its own when nothing further changes.
        quietSamples = 0
        engageSampling()
    }

    private func captureAnchor(rows: [RowsReducer.DisplayRow]) {
        guard let sample = lastSample else {
            prependCapture = nil
            retainedAnchor.key = nil
            pendingAnchorKey = nil
            return
        }
        let offset = sample.geometry.offset
        let viewportBottom = offset + sample.geometry.viewportHeight
        // The identity the reader is actually reading: prefer the most
        // precise real measurement COVERING the viewport top edge —
        // an expanded member is shorter than its enclosing group, so
        // the smallest covering measurement IS the innermost real
        // member (锚恢复); otherwise the nearest intersecting one.
        var key: String?
        // Covering-first, smallest-frame-first: an expanded member is
        // always shorter than its enclosing group, so this picks the
        // innermost real identity the reader is actually reading —
        // even when the scroll-position binding still names the group
        // (锚恢复: 优先取覆盖上缘的真实子成员).
        key = sample.rows
            .filter { $0.value.minY <= offset && $0.value.maxY > offset }
            .min { ($0.value.maxY - $0.value.minY) < ($1.value.maxY - $1.value.minY) }?.key
        if key == nil, let bound = lastPosition?.wrappedValue, sample.rows[bound] != nil {
            key = bound
        }
        if key == nil {
            key = sample.rows
                .filter { $0.value.minY < viewportBottom && $0.value.maxY > offset }
                .min { abs($0.value.minY - offset) < abs($1.value.minY - offset) }?.key
        }
        guard let key, let measured = sample.rows[key] else {
            prependCapture = nil
            retainedAnchor.key = nil
            pendingAnchorKey = key
            return
        }
        prependCapture = AnchorCapture(key: key, screenY: measured.minY - offset,
                                       minYAtCapture: measured.minY)
        retainedAnchor.key = key
        pendingAnchorKey = key
        correctionTarget = nil
        correctionSettled = false
        realCorrectionWrites = 0
    }

    func reanchorIfNeeded(rows: [RowsReducer.DisplayRow], position: Binding<String?>) {
        guard let anchorKey = pendingAnchorKey else { return }
        pendingAnchorKey = nil
        guard liveVisible, !policy.pinned else { return }
        guard !rows.contains(where: { $0.key == anchorKey }) else { return }
        if let topKey = ChatAnchorResolve.topLevelKey(for: anchorKey, in: rows) {
            position.wrappedValue = topKey
        }
    }

    // MARK: - anchor maintenance inside measurement passes

    /// The exact position correction, evaluated inside the measurement
    /// pass that just read the CURRENT geometry. The member's measured
    /// position reprices the target every pass; a clamped write retries
    /// when the effective maxOffset actually grows; a member culled out
    /// of the lazy viewport gets exactly ONE keyed coarse re-acquire
    /// toward its new group. Completion requires at least one real
    /// write since capture plus a read-back at target — stale identical
    /// readings never complete the correction (锚恢复).
    private func anchorMaintenance(_ sample: Sample) {
        guard let capture = prependCapture else { return }
        guard liveVisible, !policy.pinned else {
            releaseAnchor()
            return
        }
        let current = sample.geometry.offset
        if let measured = sample.rows[capture.key] {
            let target = measured.minY - capture.screenY
            let layoutEvidence = realCorrectionWrites > 0
                || abs(measured.minY - capture.minYAtCapture) > 0.5
            if correctionTarget != nil, layoutEvidence,
               abs(current - target) < 1 {
                // Settled at target — the capture is RETAINED, not
                // released: a later real geometry change re-prices
                // against the member's new measured position.
                if !correctionSettled {
                    correctionSettled = true
                    updateSampling()
                }
                return
            }
            correctionSettled = false
            let repriced = correctionTarget == nil
                || abs(target - (correctionTarget ?? 0)) >= 0.5
            let rangeGrew = sample.geometry.maxOffset
                > maxOffsetAtCorrectionWrite + 0.5
            if repriced || (correctionTarget != nil && rangeGrew) {
                writeOffset(target)
                correctionTarget = target
                maxOffsetAtCorrectionWrite = sample.geometry.maxOffset
            }
            return
        }
        // The member is not mounted — either culled or the layout
        // hasn't caught up. One keyed coarse re-acquire toward its new
        // group, then sleep until a mount/layout event wakes the pass.
        // A non-nil correction target never blocks this: it may be a
        // stale estimate from a frame that pre-dated the culling, and
        // the retained member must not be lost to it — the coarse
        // scroll only has to bring the group near enough for the member
        // to remount, after which exact refinement re-prices.
        guard !reacquireAttempted else { return }
        guard let rows = currentRows,
              let topKey = ChatAnchorResolve.topLevelKey(for: capture.key, in: rows) else {
            releaseAnchor()
            return
        }
        reacquireAttempted = true
        pendingAnchorKey = nil
        scrollToRow?(topKey)
    }

    func cancelAnchorForFollow() {
        releaseAnchor()
    }

    // MARK: - cold-open follow

    /// The cold-open bottom pin: follows the bottom ONLY until a real
    /// scrollable range has been reached once. Driven by the native
    /// attach, the visibility callback AND every real layout/range
    /// change through the measurement passes — never re-armed after
    /// the reader takes over (首开).
    func maintainInitialPin() {
        guard let geometry = io?.measure() else { return }
        maintainInitialPin(geometry: geometry)
    }

    private func maintainInitialPin(geometry: Geometry) {
        guard !initialPinCancelled else { return }
        guard liveVisible, liveRowCount > 0 else { return }
        guard geometry.maxOffset > 0 else { return }
        if geometry.offset >= geometry.maxOffset - 1 { return }
        writeOffset(geometry.maxOffset)
    }

    /// Whether the cold-open pin still needs measurement: it has not
    /// been cancelled and the bottom has not been reached once.
    private var coldPinOutstanding: Bool {
        guard !initialPinCancelled, liveVisible, liveRowCount > 0 else { return false }
        // No real scrollable range yet means there is nothing to
        // measure for: the pin waits ASLEEP for real layout/range
        // events — a short document never keeps a resident refresh
        //.
        guard let geometry = io?.measure(), geometry.maxOffset > 0 else { return false }
        return geometry.offset < geometry.maxOffset - 1
    }

    // MARK: - execution

    func writeOffset(_ target: Double) {
        guard let io else { return }
        let before = io.measure().offset
        if abs(before - target) < 0.01 {
            return
        }
        io.writeOffset(target)
        let measured = io.measure()
        if abs(measured.offset - before) > 0.01, correctionTarget != nil || prependCapture != nil {
            realCorrectionWrites += 1
        }
        // The write is unanimated and therefore synchronous: re-anchor
        // the measurement baseline NOW at the ACTUAL post-write
        // geometry, so the write's own effect is never input — and a
        // clamped write chains the next genuine sample correctly.
        if var baseline = lastSample {
            baseline.geometry = measured
            baseline.rows = io.measureRows()
            lastSample = baseline
        }
    }

    // MARK: - prefetch decisions

    func prefetchEnv() -> OlderPrefetch.Environment {
        guard let model, let sessionId else {
            return OlderPrefetch.Environment(hasMore: false, cursor: nil,
                historyFailed: true, visible: false, windowRevision: 0,
                cursorOutstanding: false)
        }
        let cursor = model.historyCursors[sessionId]
        return OlderPrefetch.Environment(
            hasMore: model.historyHasMore[sessionId] == true,
            cursor: cursor,
            historyFailed: model.historyEndFailed(sessionId, end: "older"),
            visible: liveVisible,
            windowRevision: model.historyWindowRevisions[sessionId] ?? 0,
            cursorOutstanding: cursor.map {
                model.olderReadOutstanding(sessionId: sessionId, cursor: $0)
            } ?? false,
            cursorInFlight: cursor.map {
                model.olderReadInFlight(sessionId: sessionId, cursor: $0)
            } ?? false)
    }

    func evaluate(_ decision: OlderPrefetch.Decision) {
        guard case .fire = decision else { return }
        rowCountAtFire = liveRowCount
        fireGeneration = inputGeneration
        guard let model, let sessionId else { return }
        inFireEvaluation = true
        defer { inFireEvaluation = false }
        // The registration itself re-validates this ticket inside the
        // model; an act already superseded never even queues.
        model.registerOlderDemand(
            sessionId: sessionId,
            epoch: model.transcriptVisibilityEpochs[sessionId],
            automatic: true,
            ticket: OlderInputTicket(surface: validatorToken,
                                     generation: inputGeneration,
                                     kind: currentInputKind.ticketKind))
        engageSampling()
    }

    /// The reading surface's verdict whether the input act identified
    /// by `ticket` is still valid — consulted at registration, at
    /// dispatch AND at the wire for AUTOMATIC demands:
    ///
    /// - `generationMatch` — the ticket belongs to THIS mount (token
    ///   identity) AND is still the current input generation. A newer
    ///   input of ANY kind, a contrary paging movement, a reversal out
    ///   of the zone, an occlusion — all moved the generation on. A
    ///   paging animation completing NORMALLY did not.
    /// - `ongoing` — kind-specific liveness at this instant: touch
    ///   consults ONLY its own pan/inertia truth; VoiceOver paging is
    ///   ongoing ONLY inside its own progress settlement; VoiceOver
    ///   focus requires the focus still resting on a row.
    /// - `continuous` — touch and resting focus re-validate liveness
    ///   at the wire; a discrete paging action validated once.
    func inputVerdict(ticket: OlderInputTicket) -> (generationMatch: Bool, ongoing: Bool, continuous: Bool) {
        guard ticket.surface === validatorToken, ticket.generation == inputGeneration else {
            return (false, false, true)
        }
        switch ticket.kind {
        case .voFocus:
            return (true, lastFocusRowKey != nil, true)
        case .voScroll:
            return (true, inFireEvaluation, false)
        case .touch:
            let live = (io?.liveDragging ?? false) || (io?.liveDecelerating ?? false)
            return (true, inFireEvaluation || panActive || live, true)
        }
    }

    /// The oldest-end cursor changed: rowsAdded is data truth, so the
    /// continuation evaluation runs synchronously.
    func historyCursorAdvanced() {
        let rowsAdded = liveRowCount - (rowCountAtFire ?? liveRowCount)
        let measured = io?.measure().offset ?? 0
        let verdict: (generationMatch: Bool, ongoing: Bool, continuous: Bool)
        if let generation = fireGeneration {
            verdict = inputVerdict(ticket: OlderInputTicket(
                surface: validatorToken, generation: generation,
                kind: currentInputKind.ticketKind))
        } else {
            verdict = (false, false, true)
        }
        let chainActive: Bool
        switch currentInputKind {
        case .touch:
            chainActive = verdict.generationMatch && verdict.ongoing
        case .voScroll, .voFocus:
            chainActive = false
        }
        let decision = machine.cursorAdvanced(
            rowsAdded: rowsAdded, distance: measured,
            viewportHeight: viewport(),
            chainActive: chainActive,
            env: prefetchEnv())
        evaluate(decision)
        updateSampling()
    }

    // MARK: - sampling lifecycle

    /// Engage the measurement loop while there is anything to measure
    /// for: real input in flight, an outstanding or in-flight older
    /// demand (whose landing needs the pre-mutation capture), or the
    /// cold-open pin still short of the bottom. Anchor corrections do
    /// NOT keep the loop alive by themselves — their progress is
    /// driven by real mount/layout/range events; when nothing changes
    /// the pass sequence settles and the loop unloads (锚恢复).
    func updateSampling() {
        var wanted = false
        if panActive || (io?.liveDragging ?? false) || (io?.liveDecelerating ?? false)
            || lastSampleDragging || lastSampleDecelerating {
            wanted = true
        }
        if !wanted, coldPinOutstanding {
            wanted = true
        }
        if !wanted, let model, let sessionId,
           let cursor = model.historyCursors[sessionId],
           model.olderReadOutstanding(sessionId: sessionId, cursor: cursor) {
            wanted = true
        }
        if !wanted, quietSamples < 3, samplingEngaged {
            // Settling tail: a few quiet passes absorb the end of
            // inertia, write bookkeeping and correction passes before
            // disengaging.
            wanted = true
        }
        if wanted {
            engageSampling()
        } else {
            disengageSampling()
        }
    }

    // MARK: - helpers

    func viewport() -> Double {
        max(1, io?.measure().viewportHeight ?? 1)
    }

    func installInputValidator() {
        guard let model, let sessionId else { return }
        model.installOlderInputValidator(sessionId: sessionId,
                                         token: validatorToken,
                                         workerCardsKick: { [weak self] in
                                             guard let self, !self.workerTaskByRowKey.isEmpty else { return }
                                             self.workerVisibilityKick()
                                         },
                                         verdict: { [weak self] ticket in
                                             self?.inputVerdict(ticket: ticket) ?? (false, false, true)
                                         })
    }

    func uninstallInputValidator() {
        guard let model, let sessionId else { return }
        model.uninstallOlderInputValidator(sessionId: sessionId,
                                           token: validatorToken)
    }
}

extension ChatScrollController.InputKind {
    var ticketKind: OlderInputTicket.Kind {
        switch self {
        case .touch: return .touch
        case .voScroll: return .voScroll
        case .voFocus: return .voFocus
        }
    }
}

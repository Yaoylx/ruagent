import Foundation
import SwiftUI
import Testing
import RuagentCore
@testable import RuagentMobile

/// §8.3b 滚动桥的测试宿主 — 一种帧 IO、一种脚本连接。
///
/// `FrameIO` 只替代系统的测量/执行/显示刷新:几何、行文档位置、
/// 原生 VO 返回值与帧节奏都由宿主脚本控制;判定链(生产控制器、
/// 状态机、真实 AppModel 与连接)原样运行。行位置必须在输入开始
/// 之前以真实可见行摆好 — 与生产注册视图一致,没有改写上一帧的
/// 后门。`height(_:)` 是文档尺寸通知,`row(_:_:_:)` 的首次新增是
/// 挂载通知;同一成员的位置变化本身不产生通知 — 生产里这条信号
/// 由保留锚的 chatDoc 坐标报告(测试经 `notifyAnchorMoved` 送达),
/// 没有通知就是负对照。

// MARK: - frame clock helpers

@MainActor func nextTurn() async {
    await withCheckedContinuation { done in DispatchQueue.main.async { done.resume() } }
}

@MainActor func idle() async { for _ in 0..<8 { await nextTurn() } }

func frameRect(_ top: Double, _ height: Double = 100) -> (minY: Double, maxY: Double) {
    (top, top + height)
}

// MARK: - the frame IO

@MainActor final class FrameIO: ChatScrollController.IO {
    var geometry = ChatScrollController.Geometry(
        offset: 0, viewportHeight: 400, documentHeight: 0, maxOffset: 0)
    /// Mounted rows' document extents by stable key — the exact truth
    /// the production registry measures into the scroll view's space.
    var frames: [String: ChatScrollController.RowMeasurement] = [:]
    weak var controller: ChatScrollController?
    var liveDragging = false
    var liveDecelerating = false
    private(set) var sampling = false
    var writes: [Double] = []
    var nativeCalls = 0
    var native: (() -> Bool)?

    func measure() -> ChatScrollController.Geometry { geometry }
    func measureRows() -> [String: ChatScrollController.RowMeasurement] { frames }
    func setSamplingActive(_ active: Bool) { sampling = active }

    func writeOffset(_ target: Double) {
        writes.append(target)
        move(min(max(0, target), geometry.maxOffset))
    }

    func performNativeScroll(_ edge: ChatScrollController.ChatScrollEdge) -> Bool {
        nativeCalls += 1
        return native?() ?? true
    }

    /// The document size notification — production contentSize KVO.
    func height(_ height: Double) {
        let changed = geometry.documentHeight != height
        geometry.documentHeight = height
        geometry.maxOffset = max(0, height - geometry.viewportHeight)
        if changed, controller?.io != nil { controller?.layoutGeometryChanged() }
    }

    /// A raw contentOffset change — user scrolling, inertia, layout
    /// displacement and clamping all look like this at the surface.
    func move(_ offset: Double) {
        geometry.offset = offset
        controller?.offsetChangedExternally()
    }

    /// A row mount or re-position. NEW keys produce the production
    /// mount notification; position changes of existing keys do NOT —
    /// that signal belongs to the retained anchor's chatDoc reporter
    /// and tests deliver it explicitly through `notifyAnchorMoved`.
    func row(_ key: String, _ top: Double, _ height: Double) {
        let added = frames[key] == nil
        frames[key] = .init(minY: top, maxY: top + height)
        if added, controller?.io != nil { controller?.layoutGeometryChanged() }
    }

    /// The retained anchor's position reporter fired — production's
    /// SwiftUI chatDoc reporting path. Tests deliver it only when the
    /// scenario actually produces the signal; omitting it is the
    /// negative control.
    func notifyAnchorMoved() {
        controller?.retainedAnchorMoved()
    }

    /// One scripted display refresh — exactly one measurement pass
    /// while the loop is engaged, none otherwise.
    func tick(_ count: Int = 1) {
        for _ in 0..<count where sampling {
            controller?.displayRefresh()
        }
    }

    // MARK: scripted input — the shapes UIKit delivers

    func begin() {
        liveDragging = true
        liveDecelerating = false
        controller?.inputBegan()
        controller?.inputChanged(translation: 0)
    }

    /// Finger movement within the current touch: translation event,
    /// then the content displacement of the same frame.
    func drag(_ translation: Double, _ offset: Double) {
        controller?.inputChanged(translation: translation)
        move(offset)
    }

    func lift(_ decelerating: Bool = false) {
        liveDragging = false
        liveDecelerating = decelerating
        controller?.inputEnded()
    }
}

// MARK: - the scripted surface end to end

/// One mounted transcript surface: real AppModel, scripted connection,
/// production controller, one frame IO. Scenarios script user paths —
/// reading, paging, prepend, focus — and assert on connection sends,
/// the model cursor and member screen positions.
@MainActor final class ChatSurface {
    let controller = ChatScrollController()
    let io = FrameIO()
    let model: AppModel
    let factory: ConnectionFactory
    let log: EventLog
    var position: String?
    var binding: Binding<String?> {
        Binding(get: { self.position }, set: { self.position = $0 })
    }
    var rows: [RowsReducer.DisplayRow] {
        RowsReducer.displayRows(model.rows(for: SID),
                                historyTruncated: model.historyHasMore[SID] == true)
    }
    var count: Int { log.count(of: "session/history") }
    var cursor: UInt64 { model.historyCursors[SID] ?? 0 }

    init(folded: Bool = false) async throws {
        let harness = makeHarness()
        model = harness.model
        factory = harness.factory
        log = harness.log
        let base = fixtureRoutes()
        factory.route = { method, params in
            // This suite drives scroll geometry on a QUIET transcript:
            // the fixture dump happens to catch its session mid-turn,
            // whose input row the dedup rules then legitimately place in
            // front of the synthetic history window. Strip the live turn
            // — scroll mechanics, not turn-input provenance, are the
            // subject here.
            if method == "session/attach",
               case var .object(fields) = base(method, params) {
                fields.removeValue(forKey: "activeTurn")
                return .object(fields)
            }
            guard method == "session/history" else { return base(method, params) }
            let last = Int(params?["beforeMessageId"]?.number ?? 501) - 1
            let first = last - 99
            let data: [JSONValue] = (folded && last < 500 ? [] : Array(first...last)).map { id in
                if (400...403).contains(id) || (405...407).contains(id) {
                    return .object(["messageId": .number(Double(id)), "kind": .string("toolCall"),
                                    "callId": .string("call-\(id)"), "name": .string("file_read"),
                                    "input": .object([:])])
                }
                return .object(["messageId": .number(Double(id)), "kind": .string("user"),
                                "text": .string("user \(id)")])
            }
            return .object(["firstMessageId": .number(Double(first)),
                            "lastMessageId": .number(Double(last)),
                            "hasMoreBefore": .bool(first > 1),
                            "rows": .array(data), "legacyFormat": .bool(false)])
        }
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.openProject(PK)
        await expectPublished("project", model.$sessions) { $0[PK]?.isEmpty == false }
        await model.view(session: try #require(model.sessions[PK]?.first), projectKey: PK)
        await expectPublished("newest", model.$historyCursors) { $0[SID] == 401 }
        controller.model = model
        controller.sessionId = SID
        controller.currentRows = rows
        controller.liveRowCount = rows.count
        controller.firstRowKey = rows.first?.key
        controller.installInputValidator()
        _ = model.syncTranscriptVisibility(sessionId: SID, visible: true)
        io.controller = controller
    }

    /// The production attach sequence: the IO binding becomes ready,
    /// the first real geometry arrives, visibility reports.
    func attach(visibleFirst: Bool = true) {
        if visibleFirst { controller.visibilityChanged(true) }
        controller.io = io
        controller.ioBindingReady()
        controller.layoutGeometryChanged()
        if !visibleFirst { controller.visibilityChanged(true) }
    }

    /// The reader is where they are because they scrolled there:
    /// a real input act cancelling the cold-open pin, then settling.
    func reading(at offset: Double) {
        io.begin()
        controller.inputChanged(translation: max(1, io.geometry.offset - offset))
        io.move(offset)
        io.tick()
        io.lift(false)
        io.tick(8)
    }

    /// The production manual-button path through the real model.
    func button() {
        controller.machine.manualFire(
            cursor: model.historyCursors[SID],
            revision: model.historyWindowRevisions[SID] ?? 0)
        controller.rowCountAtFire = controller.liveRowCount
        if model.historyEndFailed(SID, end: "older") {
            Task { await model.retryHistoryRead(sessionId: SID, end: "older") }
        } else {
            model.registerOlderDemand(sessionId: SID,
                                      epoch: model.transcriptVisibilityEpochs[SID] ?? 0,
                                      automatic: false)
        }
    }

    /// The landed older page: rows mutation, re-anchor resolution and
    /// the cursor-advanced machine pass, exactly as the view delivers.
    func prependLanded() {
        controller.currentRows = rows
        controller.liveRowCount = rows.count
        controller.rowsMutated(rows: rows, position: binding)
        controller.reanchorIfNeeded(rows: rows, position: binding)
        controller.historyCursorAdvanced()
    }

    func wait(_ cursor: UInt64) async {
        await expectPublished("land \(cursor)", model.$historyCursors) { $0[SID] == cursor }
    }

    func gate() async throws {
        let start = log.cursor()
        factory.connection(0).gate("session/history")
        model.requestNewestHistory(sessionId: SID)
        try #require(await log.nextBounded(after: start, timeout: 2, matching: {
            $0.method == "session/history" && $0.stage == "parked"
        }) != nil)
    }

    func ungate() { factory.connection(0).ungate("session/history") }

    /// The production VoiceOver paging entry.
    @discardableResult
    func page(_ edge: ChatScrollController.ChatScrollEdge) -> Bool {
        controller.voiceOverScrollAction(edge)
    }

    /// The production VoiceOver focus entry.
    func focus(_ key: String?) {
        let order = Dictionary(uniqueKeysWithValues:
            rows.enumerated().map { ($0.element.key, $0.offset) })
        controller.voiceOverFocusChanged(to: key, order: order)
    }

    /// The production visibility sequence.
    func visibility(_ visible: Bool) {
        controller.visibilityChanged(visible)
        if model.syncTranscriptVisibility(sessionId: SID, visible: visible), !visible {
            controller.machine.demandCancelled()
        }
    }
}

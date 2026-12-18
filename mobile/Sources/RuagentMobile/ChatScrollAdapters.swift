import Foundation
import SwiftUI
#if canImport(UIKit)
import UIKit
#elseif canImport(AppKit)
import AppKit
#endif

/// 平台适配层 (§8.3b)：把真实原生输入事件、真实挂载视图的测量
/// 与程序执行接进 `ChatScrollController`。
///
/// 测量（ ）：
/// - 每个顶层行与展开成员的 background 里挂一个零侵入的测量视图
///   （`ChatMeasurePoint`），按稳定键弱注册到本 mount 的登记处；
///   只有真实显示（挂载）的测点存在，离屏剔除的行自然消失。
/// - 采样只在控制器要求时运行：CADisplayLink 跟随实际显示刷新，
///   每次在同一回合读 contentOffset、可滚范围与每个测点经
///   `UIView.convert` 到宿主 scroll view 坐标系的位置 — 文档 y 与
///   offset 同源同瞬，屏内 y 由两者之差得出，正确处理 contentInset。
///   不抢 SwiftUI 的 delegate，不靠 preference 再变，结束即卸载。
///
/// 输入：
/// - pan 生命周期走 scroll view 自己的 `panGestureRecognizer` 的
///   target/action — began/changed/ended/cancelled 都到达，不影响
///   delegate；translation 是手指位移的唯一证据，程序写入不产生
///   pan 事件。
/// - contentOffset 的 KVO 只做"有变化"的触发信号（测量值本身总是
///   在采样回合重新读取），让 VoiceOver 动作的迟到进度能重新接上
///   采样；程序写入在它自己的调用内被抑制，绝不伪装成输入。
/// - VoiceOver 动作经 `accessibilityScroll(_:)` 转发给原生分页恰好
///   一次，原生 Bool（接受/拒绝）是动作的真相。
///
/// 平台观测缺口（SDK 证据，SDK evidence）：iOS 17.0–17.3 没有任何
/// 公共 API 报告 accessibility 分页动画的进行中状态；17.4+ 的
/// `isScrollAnimating` 也无法把动画归属到本动作。因此活性判定
/// 完全不读动画 getter：解闸时不凭旧进度补发，同一动作的下一
/// 实测进度重试未发游标。宁可漏发一页也不误发——焦点与手动按钮
/// 仍可达。

/// The document position of ONE retained anchor identity, reported
/// through the SwiftUI `chatDoc` coordinate space: any real layout
/// that moves this row inside the document — ancestor rearrangement,
/// height refinement, expansion reflow — changes the frame even when
/// the view's own bounds, the document height and every key stay
/// identical. Nothing is installed for unretained rows, and scrolling
/// alone never triggers a re-layout report.
struct ChatAnchorPositionReporter: View {
    let rowKey: String
    weak var controller: ChatScrollController?

    private struct MinY: Equatable {
        let key: String
        let value: Double
    }

    private struct MinYKey: PreferenceKey {
        static var defaultValue: MinY? { nil }
        static func reduce(value: inout MinY?, nextValue: () -> MinY?) {
            value = nextValue() ?? value
        }
    }

    var body: some View {
        GeometryReader { proxy in
            Color.clear.preference(
                key: MinYKey.self,
                value: MinY(key: rowKey,
                            value: proxy.frame(in: .named("chatDoc")).minY))
        }
        .allowsHitTesting(false)
        .onPreferenceChange(MinYKey.self) { report in
            guard let report, report.key == rowKey else { return }
            // Only the CURRENTLY retained identity may wake the
            // correction — a stale reporter of a handed-back anchor
            // is inert.
            guard controller?.prependCapture?.key == rowKey else { return }
            controller?.retainedAnchorMoved()
        }
    }
}

#if canImport(UIKit)
/// One mounted row/member measurement probe. Zero-opaque, zero-hit —
/// it fills its host row's background so its own bounds ARE the row's
/// extent. Registration is weak both ways: the view deregisters when
/// it leaves the window, and a deallocated view answers nothing.
@MainActor final class ChatMeasurePoint: UIView {
    var measureKey: String?
    weak var registry: ChatMeasureRegistry?

    override func willMove(toWindow newWindow: UIWindow?) {
        super.willMove(toWindow: newWindow)
        if newWindow == nil {
            if let key = measureKey { registry?.remove(key, view: self) }
        } else if let key = measureKey {
            registry?.add(key, view: self)
        }
    }

    func rekey(_ key: String, registry: ChatMeasureRegistry) {
        if measureKey != key || self.registry !== registry {
            if let old = measureKey { self.registry?.remove(old, view: self) }
            measureKey = key
            self.registry = registry
            if window != nil { registry.add(key, view: self) }
        }
    }
}

/// The weak registry of one mount's measurement probes. Only views
/// actually in a window answer; keys are the stable row/member keys.
@MainActor final class ChatMeasureRegistry {
    private var probes: [String: WeakBox] = [:]
    private final class WeakBox { weak var view: ChatMeasurePoint?; init(_ v: ChatMeasurePoint) { view = v } }
    /// A mount/unmount membership change — newly mounted rows become
    /// measurable, so a waiting correction re-reads the world.
    var membershipChanged: (() -> Void)?

    func add(_ key: String, view: ChatMeasurePoint) {
        let isNew = probes[key]?.view !== view
        probes[key] = WeakBox(view)
        if isNew { membershipChanged?() }
    }

    func remove(_ key: String, view: ChatMeasurePoint) {
        guard probes[key]?.view === view else { return }
        probes.removeValue(forKey: key)
    }

    /// The document-space vertical extent of every mounted probe,
    /// measured into the scroll view's coordinate space at THIS
    /// instant — the same coordinate system the controller's offset
    /// uses, so screen position is the difference of two same-instant
    /// reads .
    func measure(into scroll: UIScrollView) -> [String: ChatScrollController.RowMeasurement] {
        var out: [String: ChatScrollController.RowMeasurement] = [:]
        for (key, box) in probes {
            guard let view = box.view, view.window != nil else { continue }
            let rect = view.convert(view.bounds, to: scroll)
            out[key] = .init(minY: Double(rect.minY), maxY: Double(rect.maxY))
        }
        return out
    }
}

/// SwiftUI bridge: one probe per row/member, re-keyed in place so a
/// reused cell never leaks the previous row's identity.
struct ChatMeasurePointView: UIViewRepresentable {
    let key: String
    let registry: ChatMeasureRegistry

    func makeUIView(context: Context) -> ChatMeasurePoint {
        let view = ChatMeasurePoint()
        view.isUserInteractionEnabled = false
        view.backgroundColor = .clear
        view.rekey(key, registry: registry)
        return view
    }

    func updateUIView(_ view: ChatMeasurePoint, context: Context) {
        view.rekey(key, registry: registry)
    }
}

@MainActor final class UIKitTranscriptIO: NSObject, ChatScrollController.IO {
    private weak var scroll: UIScrollView?
    private weak var controller: ChatScrollController?
    private var offsetObservation: NSKeyValueObservation?
    private var sizeObservation: NSKeyValueObservation?
    private var boundsObservation: NSKeyValueObservation?
    private var insetObservation: NSKeyValueObservation?
    private var installed = false
    private var displayLink: CADisplayLink?
    private var samplingActive = false

    /// One mount's probe registry — the transcript surface hands it to
    /// every row/member `ChatMeasurePointView`.
    let registry = ChatMeasureRegistry()

    var liveDragging: Bool { scroll?.isDragging ?? false }
    var liveDecelerating: Bool { scroll?.isDecelerating ?? false }

    func measure() -> ChatScrollController.Geometry {
        guard let scroll else {
            return .init(offset: 0, viewportHeight: 1, documentHeight: 0,
                         maxOffset: .greatestFiniteMagnitude)
        }
        let offset = Double(scroll.contentOffset.y + scroll.adjustedContentInset.top)
        let viewport = max(1, Double(scroll.bounds.height
            - scroll.adjustedContentInset.top - scroll.adjustedContentInset.bottom))
        let visibleHeight = scroll.bounds.height
            - scroll.adjustedContentInset.top - scroll.adjustedContentInset.bottom
        let maximum = max(0, Double(scroll.contentSize.height - visibleHeight))
        return .init(offset: offset, viewportHeight: viewport,
                     documentHeight: Double(scroll.contentSize.height),
                     maxOffset: maximum)
    }

    func measureRows() -> [String: ChatScrollController.RowMeasurement] {
        guard let scroll else { return [:] }
        return registry.measure(into: scroll)
    }

    func setSamplingActive(_ active: Bool) {
        guard active != samplingActive else { return }
        samplingActive = active
        if active {
            let link = CADisplayLink(target: self, selector: #selector(displayTick))
            link.isPaused = false
            link.add(to: .main, forMode: .common)
            displayLink = link
        } else {
            displayLink?.invalidate()
            displayLink = nil
        }
    }

    /// One sample per actual display refresh — the layout of the pass
    /// that produced this frame is already committed when the link
    /// fires, so the measurement reads real post-layout geometry.
    @objc private func displayTick() {
        controller?.displayRefresh()
    }


    func writeOffset(_ offset: Double) {
        guard let scroll else { return }
        ScrollOffsetBridge.write(offset: offset, to: scroll)
    }

    func performNativeScroll(_ edge: ChatScrollController.ChatScrollEdge) -> Bool {
        guard let scroll else { return false }
        let direction: UIAccessibilityScrollDirection
        switch edge {
        case .top: direction = .up
        case .bottom: direction = .down
        case .leading: direction = .left
        case .trailing: direction = .right
        }
        return scroll.accessibilityScroll(direction)
    }

    /// Attach to the transcript's own scroll view exactly once per
    /// surface. The pan target/action is the gesture's own lifecycle
    /// channel — independent of any KVO guarantee on the read-only
    /// flags, and orthogonal to the delegate SwiftUI owns.
    func attach(scroll: UIScrollView, controller: ChatScrollController) {
        let rebind = self.scroll === scroll && self.controller === controller
        if !rebind {
            detach()
        }
        self.scroll = scroll
        self.controller = controller
        // Sampling start/stop follows the controller's CURRENT desired
        // state on THIS binding — re-attaching after any lifecycle gap
        // re-issues it instead of trusting stale engagement memory
        //.
        controller.ioBindingReady()
        scroll.panGestureRecognizer.addTarget(self, action: #selector(panEvent(_:)))
        installed = true
        offsetObservation = scroll.observe(\.contentOffset, options: [.new]) {
            [weak self] _, _ in
            let deliver: () -> Void = { [weak self] in
                // Trigger only: the measurement itself is always pulled
                // in the sampling pass. This channel exists so a live
                // VoiceOver action's late progress re-engages the loop.
                self?.controller?.offsetChangedExternally()
            }
            if Thread.isMainThread { deliver() } else { DispatchQueue.main.async(execute: deliver) }
        }
        boundsObservation = scroll.observe(\.bounds, options: [.new]) {
            [weak self] _, _ in
            let deliver: () -> Void = { [weak self] in
                // Viewport size changes rewrite the effective range the
                // same way content growth does.
                self?.controller?.layoutGeometryChanged()
            }
            if Thread.isMainThread { deliver() } else { DispatchQueue.main.async(execute: deliver) }
        }
        insetObservation = scroll.observe(\.contentInset, options: [.new]) {
            [weak self] _, _ in
            let deliver: () -> Void = { [weak self] in
                self?.controller?.layoutGeometryChanged()
            }
            if Thread.isMainThread { deliver() } else { DispatchQueue.main.async(execute: deliver) }
        }
        sizeObservation = scroll.observe(\.contentSize, options: [.new]) {
            [weak self] _, _ in
            let deliver: () -> Void = { [weak self] in
                // Real layout/range change: the cold-open pin follows
                // the bottom here, and sleeping anchor corrections
                // reprice against the grown effective maxOffset.
                self?.controller?.layoutGeometryChanged()
            }
            if Thread.isMainThread { deliver() } else { DispatchQueue.main.async(execute: deliver) }
        }
        registry.membershipChanged = { [weak self] in
            self?.controller?.layoutGeometryChanged()
        }
        // The initial measurement baseline: the first sample is pulled
        // synchronously so capture/correction never lack geometry.
        controller.layoutGeometryChanged()
    }

    /// The recognizer's REAL cumulative translation travels with every
    /// event — the pan-phase input truth is translation-derived, never
    /// inferred from offset movements (§8.3). Programmatic writes
    /// never produce pan events, so they can never masquerade as input.
    @objc private func panEvent(_ recognizer: UIPanGestureRecognizer) {
        guard let scroll else { return }
        let translation = Double(recognizer.translation(in: scroll).y)
        let deliver: () -> Void = { [weak self] in
            guard let self, let controller = self.controller else { return }
            switch recognizer.state {
            case .began:
                _ = controller.inputBegan()
                _ = controller.inputChanged(translation: translation)
            case .changed:
                _ = controller.inputChanged(translation: translation)
            case .ended, .cancelled, .failed:
                _ = controller.inputEnded()
            default:
                break
            }
        }
        if Thread.isMainThread { deliver() } else { DispatchQueue.main.async(execute: deliver) }
    }

    func detach() {
        offsetObservation = nil
        sizeObservation = nil
        boundsObservation = nil
        insetObservation = nil
        displayLink?.invalidate()
        displayLink = nil
        samplingActive = false
        if installed, let scroll {
            scroll.panGestureRecognizer.removeTarget(self, action: #selector(panEvent(_:)))
        }
        installed = false
        scroll = nil
    }

    deinit {
        offsetObservation?.invalidate()
        sizeObservation?.invalidate()
        boundsObservation?.invalidate()
        insetObservation?.invalidate()
        displayLink?.invalidate()
    }
}
#elseif canImport(AppKit)
@MainActor final class MacTranscriptIO: NSObject, ChatScrollController.IO {
    private var surface: MacScrollSurface?
    private weak var controller: ChatScrollController?
    private var observers: [NSObjectProtocol] = []
    /// Live-scroll notifications are the real native input lifecycle:
    /// programmatic writes never post them. Internal (not private) so
    /// the deterministic host tests can script the input the platform
    /// would deliver — the controller only ever reads it as live truth.
    var liveScrolling = false

    var liveDragging: Bool { liveScrolling }
    var liveDecelerating: Bool { false }

    func measure() -> ChatScrollController.Geometry {
        guard let surface else {
            return .init(offset: 0, viewportHeight: 1, documentHeight: 0,
                         maxOffset: .greatestFiniteMagnitude)
        }
        return .init(offset: surface.offset,
                     viewportHeight: max(1, surface.viewportHeight),
                     documentHeight: Double(surface.document.frame.height),
                     maxOffset: max(0, surface.maxOffset))
    }

    /// The macOS surface is a test host: row measurement probes are a
    /// UIKit production mechanism. Headless driving installs bare
    /// doubles instead, so this answers empty honestly.
    func measureRows() -> [String: ChatScrollController.RowMeasurement] { [:] }

    func setSamplingActive(_ active: Bool) {}


    func writeOffset(_ offset: Double) {
        surface?.write(offset: offset)
    }

    func performNativeScroll(_ edge: ChatScrollController.ChatScrollEdge) -> Bool {
        false
    }

    func attach(surface: MacScrollSurface, controller: ChatScrollController) {
        if let existing = self.surface?.scroll, existing === surface.scroll { return }
        detach()
        self.surface = surface
        self.controller = controller
        let center = NotificationCenter.default
        surface.clip.postsBoundsChangedNotifications = true
        observers.append(center.addObserver(
            forName: NSView.boundsDidChangeNotification,
            object: surface.clip, queue: nil) { [weak self] _ in
            let deliver: () -> Void = { [weak self] in
                // Trigger only: measurement passes run while the loop
                // is engaged — an idle surface gets no resident refresh.
                self?.controller?.offsetChangedExternally()
            }
            if Thread.isMainThread { deliver() } else { DispatchQueue.main.async(execute: deliver) }
        })
        surface.document.postsFrameChangedNotifications = true
        observers.append(center.addObserver(
            forName: NSView.frameDidChangeNotification,
            object: surface.document, queue: nil) { [weak self] _ in
            let deliver: () -> Void = { [weak self] in
                self?.controller?.layoutGeometryChanged()
            }
            if Thread.isMainThread { deliver() } else { DispatchQueue.main.async(execute: deliver) }
        })
        // Real native input lifecycle: wheel/trackpad scrolling posts
        // live-scroll start/end; programmatic writes never do.
        observers.append(center.addObserver(
            forName: NSScrollView.willStartLiveScrollNotification,
            object: surface.scroll, queue: nil) { [weak self] _ in
            let deliver: () -> Void = { [weak self] in
                self?.liveScrolling = true
                _ = self?.controller?.inputBegan()
            }
            if Thread.isMainThread { deliver() } else { DispatchQueue.main.async(execute: deliver) }
        })
        observers.append(center.addObserver(
            forName: NSScrollView.didEndLiveScrollNotification,
            object: surface.scroll, queue: nil) { [weak self] _ in
            let deliver: () -> Void = { [weak self] in
                self?.liveScrolling = false
                _ = self?.controller?.inputEnded()
            }
            if Thread.isMainThread { deliver() } else { DispatchQueue.main.async(execute: deliver) }
        })
        controller.layoutGeometryChanged()
    }

    func detach() {
        for observer in observers { NotificationCenter.default.removeObserver(observer) }
        observers = []
        surface = nil
        liveScrolling = false
    }
}
#endif

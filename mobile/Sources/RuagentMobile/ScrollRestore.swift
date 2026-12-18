import Foundation
#if canImport(UIKit)
import UIKit
#elseif canImport(AppKit)
import AppKit
#endif
import SwiftUI

/// ③ submit-review: exact scroll-offset save/restore for the worker
/// fullscreen pages. The pure machine (`ScrollRestore`) is platform
/// free; the bridge (`ScrollOffsetBridge`) reads and writes the REAL
/// scroll view's pixel offset. Anchors remain as a secondary identity
/// mechanism for the activity follow logic — the position itself is
/// the exact pixel.

/// Pure clamping machine: capture and restore never aim outside the
/// document, never disturb a valid mid-document position.
public enum ScrollRestore {

    /// Save a raw pixel offset into the memory, clamped into
    /// [0, maxOffset] — elastic overscroll never persists.
    public static func capture(into memory: inout WorkerPageMemory,
                               rawOffset: Double, maxOffset: Double) {
        let upper = max(maxOffset, 0)
        memory.offsetY = min(max(rawOffset, 0), upper)
    }

    /// The exact pixel to restore, clamped to the CURRENT document
    /// extent: content that shrank since the visit clamps to its end,
    /// content that grew leaves the saved position untouched.
    public static func restoreTarget(from memory: WorkerPageMemory,
                                     maxOffset: Double) -> Double? {
        guard let saved = memory.offsetY else { return nil }
        return min(max(saved, 0), max(maxOffset, 0))
    }
}

/// Real scroll-view pixel access. iOS: UIScrollView contentOffset.
/// macOS (tests + any Mac-hosted use): NSScrollView documentVisibleRect
/// / clip scrolling — the same semantics, one code path each way.
public enum ScrollOffsetBridge {

    #if canImport(UIKit)
    public typealias PlatformScrollView = UIScrollView

    public static func read(from scrollView: UIScrollView) -> Double {
        Double(scrollView.contentOffset.y + scrollView.adjustedContentInset.top)
    }

    public static func write(offset: Double, to scrollView: UIScrollView) {
        scrollView.setContentOffset(
            CGPoint(x: 0, y: CGFloat(offset) - scrollView.adjustedContentInset.top),
            animated: false)
    }

    public static func maxOffset(of scrollView: UIScrollView) -> Double {
        let visibleHeight = scrollView.bounds.height
            - scrollView.adjustedContentInset.top - scrollView.adjustedContentInset.bottom
        return max(0, Double(scrollView.contentSize.height - visibleHeight))
    }

    /// The scroll has genuinely settled: no active touch drag and no
    /// inertia deceleration. The lookback scroll trigger consumes this
    /// to retire unconsumed gesture intents — stopping never fires.
    public static func isSettled(_ scrollView: UIScrollView) -> Bool {
        !scrollView.isDragging && !scrollView.isDecelerating
    }
    #elseif canImport(AppKit)
    public typealias PlatformScrollView = NSScrollView

    public static func read(from scrollView: NSScrollView) -> Double {
        Double(scrollView.documentVisibleRect.origin.y)
    }

    public static func write(offset: Double, to scrollView: NSScrollView) {
        guard let document = scrollView.documentView else { return }
        // `scroll(_:)` makes the point the visible rect's origin — the
        // exact inverse of reading documentVisibleRect.origin.y, in
        // flipped and unflipped documents alike (verified against a
        // real NSScrollView in ScrollOffsetBridgeTests).
        document.scroll(NSPoint(x: 0, y: CGFloat(offset)))
        scrollView.reflectScrolledClipView(scrollView.contentView)
    }

    public static func maxOffset(of scrollView: NSScrollView) -> Double {
        guard let document = scrollView.documentView else { return 0 }
        return max(0, Double(document.frame.height - scrollView.contentView.bounds.height))
    }

    /// macOS hosts only the test harness: NSScrollView exposes no
    /// deceleration state, and test-driven writes are instantaneous —
    /// the scroll is always treated as settled.
    public static func isSettled(_ scrollView: NSScrollView) -> Bool {
        true
    }
    #endif
}

#if canImport(UIKit) || canImport(AppKit)
/// The transcript's probe. It lives INSIDE the transcript's own
/// ScrollView, as a direct child of the non-lazy content container —
/// never inside the lazy stack (whose children are culled exactly when
/// scrolled away), never in an overlay sibling doing a window-wide
/// search. Binding is the ancestor walk: the first scroll surface up
/// the probe's own superview chain is the transcript's own scroll —
/// correct by construction even when the window hosts other scroll
/// surfaces (composer, horizontal scrolls, panels), which is exactly
/// the failure mode of uniqueness-based discovery (§8.3 audit).
struct TranscriptScrollProbe: View {
    let foundUIKit: (AnyObject) -> Void
    let foundMac: (MacScrollProbeSurface) -> Void

    var body: some View {
        #if canImport(UIKit)
        TranscriptProbeRepresentable(found: { view in
            foundUIKit(view)
        }, foundMac: { _ in })
            .frame(width: 1, height: 1)
            .opacity(0)
            .accessibilityHidden(true)
        #else
        TranscriptProbeRepresentable(found: { _ in }, foundMac: { surface in
            foundMac(surface)
        })
            .frame(width: 1, height: 1)
            .opacity(0)
            .accessibilityHidden(true)
        #endif
    }
}

#if canImport(AppKit)
public typealias MacScrollProbeSurface = MacScrollSurface
#else
public typealias MacScrollProbeSurface = AnyObject
#endif

#if canImport(UIKit)
private struct TranscriptProbeRepresentable: UIViewRepresentable {
    let found: (UIScrollView) -> Void
    let foundMac: (AnyObject) -> Void
    func makeUIView(context: Context) -> TranscriptUIProbe {
        let probe = TranscriptUIProbe()
        probe.found = found
        return probe
    }
    func updateUIView(_ uiView: TranscriptUIProbe, context: Context) {
        uiView.found = found
        uiView.report()
    }
}

private final class TranscriptUIProbe: UIView {
    var found: ((UIScrollView) -> Void)?
    private var lastReported: ObjectIdentifier?

    override func didMoveToWindow() { report() }
    override func didMoveToSuperview() { report() }
    override func layoutSubviews() {
        super.layoutSubviews()
        report()
    }
    func report() {
        guard window != nil else { return }
        var view = superview
        while let current = view {
            if let scroll = current as? UIScrollView {
                let id = ObjectIdentifier(scroll)
                guard id != lastReported else { return }
                lastReported = id
                found?(scroll)
                return
            }
            view = current.superview
        }
    }
}
#else
private struct TranscriptProbeRepresentable: NSViewRepresentable {
    let found: (AnyObject) -> Void
    let foundMac: (MacScrollSurface) -> Void
    func makeNSView(context: Context) -> TranscriptNSProbe {
        let probe = TranscriptNSProbe()
        probe.foundMac = foundMac
        return probe
    }
    func updateNSView(_ nsView: TranscriptNSProbe, context: Context) {
        nsView.foundMac = foundMac
        nsView.report()
    }
}

private final class TranscriptNSProbe: NSView {
    var foundMac: ((MacScrollSurface) -> Void)?
    private var lastReported: ObjectIdentifier?

    override func viewDidMoveToWindow() {
        report()
    }
    override func viewDidMoveToSuperview() {
        report()
    }
    override func layout() {
        super.layout()
        report()
    }

    func report() {
        guard window != nil else { return }
        var view = superview
        while let current = view {
            // SwiftUI's scroll container is an NSScrollView subclass on
            // macOS 14+, so one public type check covers everything.
            // Crucially the ancestor walk can only reach the transcript's
            // OWN surface — no uniqueness assumption about the window.
            if let scroll = current as? NSScrollView,
               let surface = MacScrollSurface(of: scroll) {
                let id = ObjectIdentifier(scroll)
                guard id != lastReported else { return }
                lastReported = id
                foundMac?(surface)
                return
            }
            view = current.superview
        }
    }
}
#endif
#endif

#if canImport(AppKit)
/// The macOS scroll surface of the deterministic test host. SwiftUI's
/// scroll container IS an `NSScrollView` subclass on macOS 14+
/// (HostingScrollView — verified against the real hierarchy), so one
/// public AppKit type covers everything and no private class name is
/// ever matched: the geometry pair `documentVisibleRect.origin.y` /
/// `document.scroll(_:)` is exact-inverse in flipped and unflipped
/// documents alike (verified against real hosted instances in the
/// integration tests, never assumed).
public struct MacScrollSurface {
    public let scroll: NSScrollView
    public let clip: NSClipView
    public let document: NSView

    public init?(of scroll: NSScrollView) {
        guard let document = scroll.documentView else { return nil }
        self.scroll = scroll
        self.clip = scroll.contentView
        self.document = document
    }

    /// The document-space y of the visible rect's origin — the clip's
    /// bounds converted into document coordinates (what
    /// `documentVisibleRect` reports for NSScrollView documents), so 0
    /// sits at the content top in flipped and unflipped documents
    /// alike.
    public var offset: Double {
        Double(document.convert(clip.bounds, from: clip).origin.y)
    }

    public var viewportHeight: Double {
        Double(clip.bounds.height)
    }

    public var maxOffset: Double {
        max(0, Double(document.frame.height - clip.bounds.height))
    }

    /// Exact inverse of `offset`: `document.scroll(_:)` makes the point
    /// the visible rect's origin in flipped and unflipped documents
    /// alike (the same contract the NSScrollView bridge verifies).
    public func write(offset: Double) {
        document.scroll(NSPoint(x: 0, y: CGFloat(offset)))
        scroll.reflectScrolledClipView(scroll.contentView)
    }
}
#endif

#if canImport(UIKit) || canImport(AppKit)
/// A zero-size probe embedded in the scroll content: it walks the
/// superview chain to the hosting scroll view and hands it to the
/// page. Write-back happens through the bridge after layout — never
/// during the first render pass, when the document does not exist yet.
struct ScrollViewProbe: View {
    #if canImport(UIKit)
    typealias Representable = UIProbe
    #else
    typealias Representable = NSProbe
    #endif

    let found: (ScrollOffsetBridge.PlatformScrollView) -> Void

    var body: some View {
        ProbeRepresentable(found: found)
            .frame(width: 0, height: 0)
            .accessibilityHidden(true)
    }

    #if canImport(UIKit)
    struct ProbeRepresentable: UIViewRepresentable {
        let found: (UIScrollView) -> Void
        func makeUIView(context: Context) -> UIProbe {
            let probe = UIProbe()
            probe.found = found
            return probe
        }
        func updateUIView(_ uiView: UIProbe, context: Context) {
            uiView.found = found
            uiView.report()
        }
    }

    final class UIProbe: UIView {
        var found: ((UIScrollView) -> Void)?
        override func didMoveToWindow() { report() }
        override func layoutSubviews() {
            super.layoutSubviews()
            report()
        }
        func report() {
            var view = superview
            while let current = view {
                if let scroll = current as? UIScrollView {
                    found?(scroll)
                    return
                }
                view = current.superview
            }
        }
    }
    #else
    struct ProbeRepresentable: NSViewRepresentable {
        let found: (NSScrollView) -> Void
        func makeNSView(context: Context) -> NSProbe {
            let probe = NSProbe()
            probe.found = found
            return probe
        }
        func updateNSView(_ nsView: NSProbe, context: Context) {
            nsView.found = found
            nsView.report()
        }
    }

    final class NSProbe: NSView {
        var found: ((NSScrollView) -> Void)?
        override func viewDidMoveToWindow() { report() }
        override func layout() {
            super.layout()
            report()
        }
        func report() {
            var view = superview
            while let current = view {
                if let scroll = current as? NSScrollView {
                    found?(scroll)
                    return
                }
                view = current.superview
                // SwiftUI wraps content in helper views; the clip view
                // is the scroll view's contentView — walk through it.
                if let clip = current as? NSClipView,
                   let scroll = clip.superview as? NSScrollView {
                    found?(scroll)
                    return
                }
            }
        }
    }
    #endif
}
#endif
/// Layout-driven restore state machine (submit-review ③): the original
/// target stays pending until the REAL scroll range reaches it —
/// clamped write-backs never confirm, cached data being READY is never
/// mistaken for the layout being COMPLETE (there is no completeness
/// input at all: the machine has no way to hallucinate it), and the
/// only honest endings are the exact target applying or the user
/// actively scrolling away. No timers, no assumptions.
public struct ScrollRestoreController: Equatable, Sendable {
    public enum State: Equatable, Sendable {
        /// The target has not been confirmed yet — possibly forever,
        /// which is honest: content may still be growing.
        case pending
        /// The exact target offset is confirmed visible.
        case applied
        /// The user scrolled actively: the restore yields, never
        /// fighting the reader again.
        case aborted
    }

    public enum Effect: Equatable, Sendable {
        /// Write this offset to the scroll view now.
        case write(Double)
        case none
    }

    /// The ORIGINAL saved pixel target — never rewritten by clamps.
    public let target: Double
    public private(set) var state: State = .pending

    public init(target: Double) {
        self.target = target
    }

    /// A layout pass happened: decide what (if anything) to write.
    /// Growth writes the best available approximation — the reader
    /// lands near the target while the document fills in — but only a
    /// range that actually REACHES the target may ever confirm it, and
    /// nothing but the user's own scroll ends the wait early.
    public mutating func onLayout(maxOffset: Double) -> Effect? {
        guard state == .pending else { return .none }
        if maxOffset >= target {
            return .write(target)
        }
        return .write(min(target, max(maxOffset, 0)))
    }

    /// The offset a write produced. It confirms the restore ONLY when
    /// it equals the original target — a clamped position (e.g. 0 for
    /// an empty document) never does.
    public mutating func confirmOffset(_ offset: Double) {
        guard state == .pending else { return }
        if abs(offset - target) < 1.0 {
            state = .applied
        }
    }

    /// Active user scrolling ends the restore: the machine never
    /// writes again, whether or not the range later suffices.
    public mutating func userScrolled() {
        if state == .pending { state = .aborted }
    }
}

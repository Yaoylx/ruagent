import SwiftUI
import RuagentCore

/// Fixed session panels. The labels are the exact user-facing entries:
/// Workers / 计划 / 上下文与待办 / 记忆. Panel content is real RPC data
/// from AppModel; there are no demo fallbacks in production.
public enum SessionPanel: String, CaseIterable, Identifiable {
    case workers
    case plans
    case context
    case memory

    public var id: String { rawValue }
    public var title: String {
        switch self {
        case .workers: return "Workers"
        case .plans: return "计划"
        case .context: return "上下文与待办"
        case .memory: return "记忆"
        }
    }
    public var icon: String {
        switch self {
        case .workers: return "person.2"
        case .plans: return "doc.text"
        case .context: return "square.grid.3x3"
        case .memory: return "brain.head.profile"
        }
    }
}

/// A compact fixed strip. Each button is one tap into the panel; the chat
/// button is one tap back. The strip never performs detach/stop/cancel.
public struct SessionPanelStrip: View {
    @Binding var active: SessionPanel?
    @Environment(\.colorScheme) private var scheme

    public init(active: Binding<SessionPanel?>) { _active = active }

    public var body: some View {
        // Desktop Inspector.tsx:32-40 — compact text tabs in one row:
        // unselected transparent/ink-3, selected tileActive + ink, radius
        // xs. 44pt hit area comes from padding, never from a giant tile.
        HStack(spacing: 2) {
            button(nil, title: "聊天")
            ForEach(SessionPanel.allCases) { panel in
                button(panel, title: panel.title)
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(DSTheme.bg(scheme))
    }

    private func button(_ panel: SessionPanel?, title: String) -> some View {
        let selected = active == panel
        return Button {
            active = panel
        } label: {
            Text(title)
                .font(.system(size: DSTheme.Font.sm, weight: selected ? .medium : .regular))
                .lineLimit(1)
                .minimumScaleFactor(0.72)
                .foregroundStyle(selected ? DSTheme.ink(scheme) : DSTheme.ink3(scheme))
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .frame(maxWidth: .infinity, minHeight: 44)
                .background(selected ? DSTheme.tileActive(scheme) : Color.clear)
                .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.xs))
                .contentShape(Rectangle())
                .accessibilityIdentifier(panel == nil ? "panel-strip-chat" : "panel-strip-\(panel!.rawValue)")
        }
        .buttonStyle(.plain)
        .accessibilityLabel(title)
        .accessibilityHint(selected ? "当前页面" : "打开\(title)")
    }
}

public struct SessionPanelView: View {
    @ObservedObject var model: AppModel
    let sessionId: String
    let panel: SessionPanel

    public init(model: AppModel, sessionId: String, panel: SessionPanel,
                initialPlan: String? = nil, initialMemoryRef: String? = nil,
                panelExposed: Bool = true,
                openWorkerFullscreen: ((String, String?) -> Void)? = nil) {
        self.model = model; self.sessionId = sessionId; self.panel = panel
        self.initialPlan = initialPlan; self.initialMemoryRef = initialMemoryRef
        self.panelExposed = panelExposed
        self.openWorkerFullscreen = openWorkerFullscreen
    }

    /// Test/preview support; production ChatView passes nil for both.
    var initialPlan: String? = nil
    var initialMemoryRef: String? = nil
    /// Whether the panel surface is actually exposed right now — the
    /// fullscreen worker overlay, a sheet, an alert or a non-active scene
    /// covers it without unmounting. Defaulted true so existing tests and
    /// previews keep their established behavior; production ChatView
    /// passes the real accounting.
    var panelExposed: Bool = true
    /// Worker row tap opens the fullscreen overlay (production wires it;
    /// previews omit it and rows just don't navigate).
    var openWorkerFullscreen: ((String, String?) -> Void)? = nil

    public var body: some View {
        // Panel data only loads once this session's project grant is
        // verified on the CURRENT connection — cached bodies never
        // render and no RPC goes out before then (T4/D). The task id
        // includes the verification state so the load fires the moment
        // verification lands while the panel is visible — the user does
        // NOT exit and re-enter.
        let verified = model.rowsVisible(sessionId: sessionId)
        return Group {
            if verified {
                switch panel {
                case .workers: WorkersPanel(model: model, sessionId: sessionId,
                                            panelExposed: panelExposed,
                                            openFullscreen: openWorkerFullscreen)
                case .plans: PlansPanel(model: model, sessionId: sessionId, initialSelection: initialPlan)
                case .context: ContextPanel(model: model, sessionId: sessionId)
                case .memory: MemoryPanel(model: model, sessionId: sessionId, initialOpenRef: initialMemoryRef)
                }
            } else {
                VStack(spacing: 8) {
                    ProgressView()
                    Text("正在核验授权…")
                        .font(.system(size: DSTheme.Font.sm))
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .task(id: "\(panel.rawValue)|\(verified)") {
            guard verified else { return }
            switch panel {
            case .workers:
                guard panelExposed else { return }
                await model.loadWorkersPanel(sessionId: sessionId)
            case .plans: await model.loadPlansPanel(sessionId: sessionId)
            case .context: await model.loadContextPanel(sessionId: sessionId)
            case .memory: await model.loadMemoryPanel(sessionId: sessionId)
            }
        }
    }
}

private struct PanelStateView: View {
    let loading: Bool
    let error: String?
    let empty: Bool
    let emptyText: String
    var body: some View {
        // Data and loading/error are INDEPENDENT, never mutually
        // exclusive: with existing rows visible, a background refresh is
        // a small non-blocking indicator and an error sits beside the
        // data — the old content never disappears mid-refresh (D).
        // No chrome at all once content loaded fine (errata §3).
        if !loading && error == nil && !empty {
            EmptyView()
        } else {
            content
        }
    }

    private var content: some View {
        VStack(spacing: 6) {
            if loading && !empty {
                // Compact non-blocking refresh badge above existing data.
                HStack(spacing: 6) {
                    ProgressView().controlSize(.small)
                    Text("正在刷新…")
                        .font(.system(size: DSTheme.Font.xs))
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 4)
            } else if loading {
                ProgressView().padding(24)
            }
            if let error {
                Label(error, systemImage: "exclamationmark.triangle")
                    .font(.system(size: DSTheme.Font.sm))
                    .foregroundStyle(.red)
                    .multilineTextAlignment(.center)
                    .padding(.horizontal, 24)
                    .padding(.vertical, 6)
            } else if empty && !loading {
                Text(emptyText)
                    .font(.system(size: DSTheme.Font.sm))
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: .infinity)
                    .padding(24)
            }
        }
        .frame(maxWidth: .infinity)
    }
}

private extension JSONValue {
    var objectValue: [String: JSONValue]? {
        if case let .object(value) = self { return value }
        return nil
    }
    // `text`/`num` live in ContextStatusRender.swift so the pure render
    // logic and the panel share exactly one accessor implementation.
}

// MARK: Workers

/// Frame + viewport measurement for the workers panel scroll surface —
/// the same preference-keyed report the session directory uses, keyed by
/// task id. Loaded rows publish their global frame after layout; the
/// intersection is computed once per layout pass.
private struct WorkerRowFrame: Equatable {
    let serial: Int
    let frame: CGRect
    let ordinal: Int?

    init(serial: Int, frame: CGRect, ordinal: Int? = nil) {
        self.serial = serial
        self.frame = frame
        self.ordinal = ordinal
    }
}

private struct WorkerRowFramesKey: PreferenceKey {
    static let defaultValue: [String: WorkerRowFrame] = [:]
    static func reduce(value: inout [String: WorkerRowFrame], nextValue: () -> [String: WorkerRowFrame]) {
        for (id, next) in nextValue() {
            if let current = value[id], current.serial > next.serial {
                continue
            }
            value[id] = next
        }
    }
}

private struct WorkerPanelViewportFrame: Equatable {
    let serial: Int
    let frame: CGRect
}

private struct WorkerPanelViewportKey: PreferenceKey {
    static let defaultValue = WorkerPanelViewportFrame(serial: -1, frame: .zero)
    static func reduce(value: inout WorkerPanelViewportFrame, nextValue: () -> WorkerPanelViewportFrame) {
        let next = nextValue()
        if next.serial >= value.serial {
            value = next
        }
    }
}

struct WorkersPanel: View {
    @ObservedObject var model: AppModel
    let sessionId: String
    /// Row tap opens the task's fullscreen overlay (§5): the list stays
    /// mounted beneath it, so returning lands at the same position.
    /// Nil in previews/tests — rows render without navigation.
    var openFullscreen: ((String, String?) -> Void)? = nil
    /// Whether the panel surface is actually exposed — the fullscreen
    /// worker overlay, a sheet, an alert covers it without unmounting.
    /// Defaulted true so existing previews/tests keep their behavior.
    var panelExposed: Bool = true
    @StateObject private var scroller: DirectoryScrollController
    @Environment(\.colorScheme) private var scheme
    /// Identity of this mounted panel surface; the fullscreen overlay or
    /// any occlusion invalidates interaction immediately.
    @State private var surfaceOwner = UUID().uuidString
    @State private var viewportFrame = WorkerPanelViewportFrame(serial: -1, frame: .zero)
    @State private var rowFrames: [String: WorkerRowFrame] = [:]
    /// VoiceOver focus alone governs placeholder loading. Layout,
    /// scrolling and preference updates never mutate this value.
    @AccessibilityFocusState private var focusedTaskId: String?
    @Environment(\.scenePhase) private var scenePhase

    init(model: AppModel, sessionId: String,
         panelExposed: Bool = true,
         openFullscreen: ((String, String?) -> Void)? = nil) {
        _model = ObservedObject(wrappedValue: model)
        self.sessionId = sessionId
        self.panelExposed = panelExposed
        self.openFullscreen = openFullscreen
        _scroller = StateObject(wrappedValue: DirectoryScrollController(
            scope: workerPanelScrollScope(model: model, sessionId: sessionId)))
    }

    private var ownsCurrentSurface: Bool {
        model.isWorkerPanelSurfaceOwner(sessionId: sessionId, owner: surfaceOwner)
    }

    /// The exposure the model is told about: the parent's covering
    /// surfaces AND the system foreground phase. While false the panel
    /// stays mounted — list and scroll position intact — but issues no
    /// reads of its own; re-exposure replays exactly the recorded backlog.
    private var effectiveExposed: Bool {
        panelExposed && scenePhase == .active
    }

    /// The pass's rows in the server's fixed `(createdAtMs desc, taskId
    /// desc)` ordering. Nothing re-sorts by activity or update time: a
    /// running task keeps its window position while only its status
    /// refreshes in place.
    private var ordering: [String] {
        model.workerWindowOrder(sessionId: sessionId)
    }

    /// Live workers of the engine: the ONLY input of the top in-progress
    /// strip — never merged into the list ordering.
    private var liveWorkers: [String: SyncEngine.WorkerActivity] {
        model.engines[sessionId]?.workers ?? [:]
    }

    /// Finds the foremost mounted missing row at or after the cached
    /// boundary using only the bounded mounted-frame preference
    /// dictionary — fast flings read the gap actually intersecting the
    /// viewport, without scanning the ordering.
    private func foremostVisibleMissingFrame(boundary: SessionDirectoryBoundary,
                                             serial: Int,
                                             viewport: CGRect) -> (id: String, ordinal: Int, frame: CGRect)? {
        var best: (id: String, ordinal: Int?, frame: CGRect)?
        for (id, measured) in rowFrames {
            guard measured.serial == serial,
                  measured.frame.intersects(viewport),
                  model.workerRow(sessionId: sessionId, taskId: id) == nil else { continue }
            if let ordinal = measured.ordinal,
               ordinal < boundary.ordinal { continue }
            if let current = best {
                if measured.frame.minY < current.frame.minY
                    || (measured.frame.minY == current.frame.minY && id < current.id) {
                    best = (id, measured.ordinal, measured.frame)
                }
            } else {
                best = (id, measured.ordinal, measured.frame)
            }
        }
        guard let best else { return nil }
        let ordinal = best.ordinal
            ?? ordering.firstIndex(of: best.id)
            ?? -1
        guard ordinal >= boundary.ordinal else { return nil }
        return (best.id, ordinal, best.frame)
    }

    /// Hands only the boundary row and its immediate predecessor to the
    /// scroll-demand controller. Geometry updates never mint input; they
    /// only reprice demand when a real pan, inertia offset or accepted
    /// native VoiceOver scroll subsequently arrives. Overlay occlusion and
    /// loss of surface ownership disallow interaction immediately.
    private func updatePanelScrollGeometry() {
        let serial = model.workerWindowLayoutStamps[sessionId] ?? -1
        let allowed = ownsCurrentSurface && effectiveExposed
        guard allowed,
              serial >= 0,
              viewportFrame.serial == serial,
              viewportFrame.frame.height > 0,
              let boundary = model.workerWindowBoundaries[sessionId] else {
            scroller.updateGeometry(nil,
                                    serial: serial,
                                    interactionAllowed: allowed,
                                    surfaceOwner: surfaceOwner)
            return
        }

        let measuredViewport = viewportFrame.frame
        let boundaryFrame = rowFrames[boundary.rowId]?.serial == serial
            ? rowFrames[boundary.rowId]?.frame
            : nil

        var precedingFrame: CGRect?
        if let precedingId = boundary.precedingRowId,
           rowFrames[precedingId]?.serial == serial {
            precedingFrame = rowFrames[precedingId]?.frame
        }

        var measurement = DirectoryScrollMeasurement.measure(viewport: measuredViewport,
                                                             boundary: boundaryFrame,
                                                             preceding: precedingFrame)
        var visibleMissing: (id: String, ordinal: Int, frame: CGRect)?
        if measurement.isPast || boundaryFrame == nil,
           let missing = foremostVisibleMissingFrame(boundary: boundary,
                                                     serial: serial,
                                                     viewport: measuredViewport) {
            visibleMissing = missing
            measurement = DirectoryScrollMeasurement.measure(viewport: measuredViewport,
                                                             boundary: missing.frame,
                                                             preceding: nil)
        }
        let referenceMinY = (boundaryFrame?.minY ?? precedingFrame?.maxY).map {
            $0 - measuredViewport.minY
        }
        let witnessViewport = measuredViewport.insetBy(dx: 0,
                                                       dy: -measuredViewport.height)
        let visibleMissingId = visibleMissing?.id
        let mountedReferences: [DirectoryScrollReferenceRow] = rowFrames.compactMap { id, measured in
            guard measured.serial == serial,
                  measured.frame.height > 0,
                  (measured.frame.intersects(witnessViewport) || id == visibleMissingId) else { return nil }
            return DirectoryScrollReferenceRow(id: id,
                                               ordinal: measured.ordinal ?? -1,
                                               minY: Double(measured.frame.minY - measuredViewport.minY),
                                               height: Double(measured.frame.height))
        }
        scroller.updateGeometry(
            DirectoryScrollGeometry(boundaryId: boundary.rowId,
                                    distance: measurement.distance,
                                    isPast: measurement.isPast,
                                    viewportLength: measuredViewport.height,
                                    layoutSerial: serial,
                                    referenceRowId: boundary.rowId,
                                    referenceMinY: referenceMinY.map(Double.init),
                                    referenceRows: mountedReferences,
                                    visibleMissingId: visibleMissing?.id,
                                    visibleMissingOrdinal: visibleMissing?.ordinal,
                                    boundaryOrdinal: boundary.ordinal),
            serial: serial,
            interactionAllowed: true,
            surfaceOwner: surfaceOwner)
    }

    /// The intersecting mounted row ids feed the model once per measured
    /// change: they are the membership-reconcile's visible input, never a
    /// prefetch source.
    private func updateVisibleRows() {
        updatePanelScrollGeometry()
        guard ownsCurrentSurface else { return }
        let serial = model.workerWindowLayoutStamps[sessionId] ?? -1
        guard serial >= 0,
              viewportFrame.serial == serial else { return }
        let ids: Set<String> = Set(rowFrames.compactMap { (id, measured) -> String? in
            guard measured.serial == serial,
                  measured.frame.intersects(viewportFrame.frame) else { return nil }
            return id
        })
        model.setVisibleWorkerRows(sessionId: sessionId, owner: surfaceOwner, ids: ids)
    }

    /// VoiceOver browsing of a placeholder enters the shared bounded batch
    /// path: validate owner, epoch, grant and scene, join any read already
    /// covering the row instead of duplicating it, await it BEFORE
    /// re-checking the same focus and its stamped intersecting row, and
    /// only then dispatch for the still-latest uncovered focus. Distant
    /// explicit focus keeps its precise point read. Nothing here polls,
    /// retries a failed row or window, or cancels another read.
    private func loadFocusedMissingWorker(_ focused: String, owner: String) async -> Bool {
        guard ownsCurrentSurface,
              effectiveExposed,
              model.isWorkerPanelSurfaceOwner(sessionId: sessionId, owner: owner),
              model.rowsVisible(sessionId: sessionId),
              let demand = scroller.focusDemand(for: focused) else { return false }

        if let task = scroller.inFlightPageTask {
            let covered = scroller.coversInFlight(focused)
            let loaded = await task.value
            if covered {
                if model.workerRow(sessionId: sessionId, taskId: focused) != nil { return true }
                if loaded || model.workerRowError(sessionId: sessionId, taskId: focused) != nil {
                    return false
                }
            } else if let rowRead = model.workerRowReadTask(sessionId: sessionId, taskId: focused) {
                _ = try? await rowRead.value
                if model.workerRow(sessionId: sessionId, taskId: focused) != nil { return true }
                if model.workerRowError(sessionId: sessionId, taskId: focused) != nil { return false }
            }
        } else if let read = model.workerWindowPageReadTask(sessionId: sessionId) {
            let covered = model.workerWindowReadCovers(sessionId: sessionId, taskId: focused)
            _ = try? await read.value
            if covered { return model.workerRow(sessionId: sessionId, taskId: focused) != nil }
        } else if let window = model.workerWindowReadTask(sessionId: sessionId) {
            await window.value
        }

        guard !Task.isCancelled,
              ownsCurrentSurface,
              effectiveExposed,
              model.isWorkerPanelSurfaceOwner(sessionId: sessionId, owner: owner),
              model.rowsVisible(sessionId: sessionId) else {
            return model.workerRow(sessionId: sessionId, taskId: focused) != nil
        }
        if model.workerRow(sessionId: sessionId, taskId: focused) != nil { return true }
        if model.workerRowError(sessionId: sessionId, taskId: focused) != nil { return false }
        guard let current = scroller.focusDemand(for: focused),
              current.epoch == demand.epoch else { return false }

        let serial = model.workerWindowLayoutStamps[sessionId] ?? -1
        let measured = rowFrames[focused]
        let intersectsNow = measured?.serial == serial &&
            viewportFrame.serial == serial &&
            measured?.frame.intersects(viewportFrame.frame) == true

        if demand.visibleAtInput {
            guard intersectsNow else { return false }
            if let task = scroller.requestFocusedAutomaticPage(sessionId: focused) {
                return await task.value
            }
            return model.workerRow(sessionId: sessionId, taskId: focused) != nil
        }

        if intersectsNow {
            if let task = scroller.requestFocusedAutomaticPage(sessionId: focused) {
                return await task.value
            }
            return model.workerRow(sessionId: sessionId, taskId: focused) != nil
        }

        // Distant explicit focus: the precise point read of this one id.
        guard scroller.focusDemand(for: focused)?.epoch == demand.epoch else { return false }
        await model.loadWorkerRow(sessionId: sessionId, taskId: focused)
        return true
    }

    var body: some View {
        let windowSerial = model.workerWindowLayoutStamps[sessionId] ?? -1

        ScrollView {
            LazyVStack(alignment: .leading, spacing: 8) {
                PanelStateView(
                    loading: model.panelLoading[sessionId]?.contains("workers") == true,
                    error: nil,
                    empty: ordering.isEmpty && model.workerWindowOrders[sessionId] != nil,
                    emptyText: "这个会话没有 worker 任务。")
                if let error = model.panelErrors[sessionId]?["workers"] {
                    HStack(spacing: 8) {
                        Label(error, systemImage: "exclamationmark.triangle")
                            .font(.system(size: DSTheme.Font.sm))
                            .foregroundStyle(.red)
                            .multilineTextAlignment(.leading)
                        Spacer()
                        Button("重试") {
                            Task { await model.retryWorkersPanelRead(sessionId: sessionId) }
                        }
                        .font(.system(size: DSTheme.Font.sm))
                        .frame(minWidth: 44, minHeight: 44)
                        .accessibilityLabel("重试读取 Workers")
                    }
                    .padding(.horizontal, 4)
                }
                // The in-progress strip reads ONLY the live engine: it is
                // not part of the list and reorders nothing underneath.
                inProgressStrip
                ForEach(Array(ordering.enumerated()), id: \.element) { ordinal, taskId in
                    if let row = model.workerRow(sessionId: sessionId, taskId: taskId) {
                        workerRow(row, ordinal: ordinal, serial: windowSerial)
                    } else {
                        placeholderRow(taskId, ordinal: ordinal, serial: windowSerial)
                    }
                }
                // The batch button mirrors the session directory: one tap
                // is exactly one batch of the next 30 missing rows, walking
                // the pass to the last row without any gesture.
                if model.workerWindowComplete[sessionId] == false,
                   model.panelErrors[sessionId]?["workers"] == nil,
                   !ordering.isEmpty {
                    Button {
                        Task { await model.loadMoreWorkerRows(sessionId: sessionId) }
                    } label: {
                        HStack {
                            Spacer()
                            Text("加载更多任务")
                            Spacer()
                        }
                    }
                    .frame(minHeight: 44)
                    .accessibilityLabel("加载更多任务")
                }
            }
            .padding(12)
        }
        #if canImport(UIKit)
        .accessibilityScrollAction { edge in
            let mapped: DirectoryScrollEdge
            switch edge {
            case .top: mapped = .top
            case .bottom: mapped = .bottom
            case .leading: mapped = .leading
            case .trailing: mapped = .trailing
            default: return
            }
            _ = scroller.voiceOverScrollAction(mapped)
        }
        #endif
        .background(
            GeometryReader { proxy in
                Color.clear
                    .preference(key: WorkerPanelViewportKey.self,
                                value: WorkerPanelViewportFrame(serial: windowSerial,
                                                                frame: proxy.frame(in: .global)))
            }
        )
        .refreshable { await model.loadWorkersPanel(sessionId: sessionId, force: true) }
        .onPreferenceChange(WorkerPanelViewportKey.self) { frame in
            guard frame.serial >= 0,
                  frame.serial == model.workerWindowLayoutStamps[sessionId],
                  frame.serial >= viewportFrame.serial else { return }
            viewportFrame = frame
            updateVisibleRows()
        }
        .onPreferenceChange(WorkerRowFramesKey.self) { frames in
            guard ownsCurrentSurface,
                  let currentSerial = model.workerWindowLayoutStamps[sessionId],
                  currentSerial >= 0 else { return }
            let currentFrames = frames.filter { $0.value.serial == currentSerial }
            guard !currentFrames.isEmpty || frames.isEmpty else { return }
            rowFrames = currentFrames
            updateVisibleRows()
        }
        .onChange(of: scenePhase) { _ in
            updatePanelScrollGeometry()
        }
        .onChange(of: effectiveExposed) { _ in
            // Coverage changes the interaction gate immediately: demand
            // minted while covered must never reach the model even before
            // its own exposure veto.
            updatePanelScrollGeometry()
        }
        .onChange(of: model.workerWindowBoundaries[sessionId]) { _ in
            updatePanelScrollGeometry()
        }
        .onChange(of: focusedTaskId) { focused in
            scroller.focusChanged(sessionId: focused)
            guard ownsCurrentSurface,
                  let focused,
                  model.workerRow(sessionId: sessionId, taskId: focused) == nil else { return }
            let owner = surfaceOwner
            Task {
                _ = await loadFocusedMissingWorker(focused, owner: owner)
            }
        }
        .onChange(of: effectiveExposed) { exposed in
            model.setWorkerPanelExposed(sessionId: sessionId, owner: surfaceOwner,
                                        exposed: exposed)
        }
        .onAppear {
            // Claim and mark the visible demand synchronously before any
            // asynchronous read can resolve; reopening with the same
            // retained value is a valid new claim. The exposure report
            // lands in the same breath so an initially covered appearance
            // never counts as exposed even for one frame.
            model.claimWorkerPanelSurface(sessionId: sessionId, owner: surfaceOwner)
            model.setWorkerPanelExposed(sessionId: sessionId, owner: surfaceOwner,
                                        exposed: effectiveExposed)
        }
        .onDisappear {
            scroller.detach()
            guard model.isWorkerPanelSurfaceOwner(sessionId: sessionId, owner: surfaceOwner) else { return }
            rowFrames = [:]
            viewportFrame = WorkerPanelViewportFrame(serial: -1, frame: .zero)
            model.setVisibleWorkerRows(sessionId: sessionId, owner: surfaceOwner, ids: [])
            model.endWorkerPanelSurface(sessionId: sessionId, owner: surfaceOwner)
        }
    }

    /// The engine-owned in-progress strip: live workers in a queued /
    /// running / waiting state, one compact chip per task, opening the
    /// same fullscreen as a list row. It is never merged into the window
    /// ordering below — a task's position in the pass belongs to the
    /// server ordering alone.
    @ViewBuilder
    private var inProgressStrip: some View {
        let active = liveWorkers.values.filter {
            !$0.phase.isTerminal
        }.sorted { $0.taskId < $1.taskId }
        if !active.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                Text("进行中")
                    .font(.system(size: DSTheme.Font.xs, weight: .semibold))
                    .foregroundStyle(DSTheme.ink3(scheme))
                ForEach(active, id: \.taskId) { live in
                    Button {
                        openFullscreen?(live.taskId, WorkerFullscreenOverlay.phaseText(live.phase, waiting: model.engines[sessionId]?.waitingForInput(live.taskId) ?? false))
                    } label: {
                        HStack(spacing: 8) {
                            Image(systemName: "circle.fill")
                                .font(.system(size: 7))
                                .foregroundStyle(DSTheme.warning(scheme))
                            Text(live.taskId)
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(DSTheme.ink2(scheme))
                                .lineLimit(1)
                            Spacer()
                            Text(WorkerFullscreenOverlay.localizedStatus(WorkerFullscreenOverlay.phaseText(live.phase, waiting: model.engines[sessionId]?.waitingForInput(live.taskId) ?? false)))
                                .font(.system(size: DSTheme.Font.xs))
                                .foregroundStyle(DSTheme.warning(scheme))
                        }
                        .padding(.horizontal, 10)
                        .frame(maxWidth: .infinity, minHeight: 36)
                        .background(DSTheme.warning(scheme).opacity(scheme == .dark ? 0.14 : 0.09))
                        .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.sm))
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("worker-live-\(live.taskId)")
                }
            }
        }
    }

    @ViewBuilder
    private func workerRow(_ row: Wire.WorkerRow, ordinal: Int, serial: Int) -> some View {
        let taskId = row.taskId
        let live = liveWorkers[taskId]
        // 可信终态共用一个判断: the panel row, the fullscreen header
        // and the result body all read the same selection — live
        // result beats bare finished, live error is failed.
        let status = WorkerFullscreenOverlay.displayStatus(
            live: live, detailStatus: row.status,
            waiting: model.engines[sessionId]?.waitingForInput(taskId) ?? false)
        VStack(alignment: .leading, spacing: 6) {
            Button {
                openFullscreen?(taskId, status)
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: statusIcon(status))
                        .foregroundStyle(statusColor(status))
                    VStack(alignment: .leading, spacing: 2) {
                        Text(row.profile ?? taskId)
                            .font(.system(size: DSTheme.Font.base, weight: .semibold))
                            .foregroundStyle(DSTheme.ink(scheme))
                        Text(taskId)
                            .font(.system(size: 11, design: .monospaced))
                            .foregroundStyle(DSTheme.ink4(scheme))
                            .lineLimit(1)
                    }
                    Spacer()
                    Text(statusLabel(status))
                        .font(.system(size: DSTheme.Font.xs))
                        .foregroundStyle(statusColor(status))
                    if openFullscreen != nil {
                        Image(systemName: "chevron.right")
                            .font(.system(size: 12))
                            .foregroundStyle(DSTheme.ink4(scheme))
                    }
                }
                .padding(10)
                .frame(maxWidth: .infinity, minHeight: 44)
                .background(DSTheme.tile(scheme))
                .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.md))
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("worker-row-\(taskId)")

            // Rows render exactly the light-row fields: the prompt and
            // result PREVIEWS. Full text belongs to the fullscreen
            // `worker/get` — never substituted here.
            if !row.promptPreview.isEmpty {
                Text(row.promptPreview)
                    .font(.system(size: DSTheme.Font.sm))
                    .foregroundStyle(DSTheme.ink2(scheme))
                    .lineLimit(2)
            }
            if let result = row.result, !result.isEmpty {
                Text(row.status == "failed" ? "失败：\(result)" : result)
                    .font(.system(size: DSTheme.Font.sm))
                    .foregroundStyle(row.status == "failed" ? DSTheme.error(scheme) : DSTheme.ink2(scheme))
            }
            if let rowError = model.workerRowError(sessionId: sessionId, taskId: taskId) {
                HStack(spacing: 8) {
                    Text(rowError)
                        .font(.system(size: DSTheme.Font.xs))
                        .foregroundStyle(DSTheme.error(scheme))
                        .lineLimit(2)
                    Spacer()
                    Button("重试") {
                        Task { await model.retryWorkerRow(sessionId: sessionId, taskId: taskId) }
                    }
                    .font(.system(size: DSTheme.Font.xs))
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
            }
        }
        .padding(.vertical, 3)
        .background(
            GeometryReader { proxy in
                ZStack {
                    Color.clear
                        .preference(key: WorkerRowFramesKey.self,
                                    value: [taskId: WorkerRowFrame(serial: serial,
                                                                   frame: proxy.frame(in: .global),
                                                                   ordinal: ordinal)])
                    DirectoryScrollProbe(controller: scroller,
                                         rowId: taskId,
                                         ordinal: ordinal,
                                         layoutSerial: serial)
                }
            }
        )
    }

    /// A row of the window whose body is not loaded yet: the id is the
    /// only truth shown. One tap is exactly one batch; VoiceOver focus
    /// landing here enters the same bounded batch path as scrolling.
    @ViewBuilder
    private func placeholderRow(_ taskId: String, ordinal: Int, serial: Int) -> some View {
        let rowError = model.workerRowError(sessionId: sessionId, taskId: taskId)
        VStack(alignment: .leading, spacing: 6) {
            Button {
                if rowError != nil {
                    // A failed row is retried only by its own explicit
                    // retry — never as a side effect of batch loading.
                    Task { await model.retryWorkerRow(sessionId: sessionId, taskId: taskId) }
                } else {
                    Task { await model.loadMoreWorkerRows(sessionId: sessionId) }
                }
            } label: {
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("任务尚未加载")
                            .font(.system(size: DSTheme.Font.base))
                            .foregroundStyle(DSTheme.ink2(scheme))
                        Text(taskId)
                            .font(.system(size: 11, design: .monospaced))
                            .foregroundStyle(DSTheme.ink4(scheme))
                            .lineLimit(1)
                        if let rowError {
                            Text(rowError)
                                .font(.system(size: DSTheme.Font.xs))
                                .foregroundStyle(.red)
                                .lineLimit(2)
                        }
                    }
                    Spacer()
                    Text(rowError != nil ? "重试" : "加载")
                        .font(.system(size: DSTheme.Font.sm))
                        .foregroundStyle(DSTheme.ink2(scheme))
                }
                .padding(10)
                .frame(maxWidth: .infinity, minHeight: 44)
                .background(DSTheme.tile(scheme))
                .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.md))
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(rowError != nil
                ? "任务 \(taskId) 读取失败，点按重试"
                : "任务 \(taskId) 尚未加载，点按加载一批")
            .accessibilityIdentifier("worker-placeholder-\(taskId)")
            .accessibilityFocused($focusedTaskId, equals: taskId)
        }
        .padding(.vertical, 3)
        .background(
            GeometryReader { proxy in
                ZStack {
                    Color.clear
                        .preference(key: WorkerRowFramesKey.self,
                                    value: [taskId: WorkerRowFrame(serial: serial,
                                                                   frame: proxy.frame(in: .global),
                                                                   ordinal: ordinal)])
                    DirectoryScrollProbe(controller: scroller,
                                         rowId: taskId,
                                         ordinal: ordinal,
                                         layoutSerial: serial)
                }
            }
        )
    }

    private func statusLabel(_ status: String) -> String {
        // One vocabulary everywhere: the fullscreen's localizedStatus
        // is the production function — the panel can never diverge
        // (待检视 vs 待检查) or render a raw status again.
        WorkerFullscreenOverlay.localizedStatus(status)
    }
    private func statusIcon(_ status: String) -> String {
        switch status {
        case "running": return "circle.fill"
        case "completed", "finished": return "checkmark.circle.fill"
        case "failed": return "xmark.circle.fill"
        default: return "clock"
        }
    }
    private func statusColor(_ status: String) -> Color {
        switch status {
        case "running": return DSTheme.warning(scheme)
        case "completed", "finished": return DSTheme.success(scheme)
        case "failed": return DSTheme.error(scheme)
        default: return DSTheme.ink4(scheme)
        }
    }
}

func pretty(_ value: JSONValue) -> String {
    // JSONEncoder, never JSONSerialization (same hardening as
    // RowsReducer.detail): an arbitrary JSONValue can be a top-level
    // scalar, whose NSJSONSerialization write raises an Objective-C
    // exception (invalid top-level type) that Swift `try?` can never
    // catch. Encoding failures (non-finite numbers) surface as real
    // Swift errors and degrade to the compact serialization.
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
    guard let data = try? encoder.encode(value)
    else { return (try? value.serialized()) ?? "" }
    return String(data: data, encoding: .utf8) ?? ""
}

// MARK: Plans

struct PlansPanel: View {
    @ObservedObject var model: AppModel
    let sessionId: String
    /// Test/preview support: opens one plan body without user input.
    var initialSelection: String? = nil
    @State private var selected: String?
    @Environment(\.colorScheme) private var scheme

    /// Desktop ordering: most recently modified first (errata §3). The
    /// server returns names ascending; ordering is a VIEW concern.
    private var rows: [JSONValue] {
        (model.panelData[sessionId]?["plans"]?.array ?? []).sorted {
            ($0.num("modifiedMs") ?? 0) > ($1.num("modifiedMs") ?? 0)
        }
    }

    private func modifiedText(_ ms: Double) -> String {
        // Foundation month-day-hour-minute rendering pinned to the product
        // development language: the template is ordered per zh-Hans
        // (M月d日 HH:mm), never following the system locale.
        let date = Date(timeIntervalSince1970: ms / 1000)
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "zh-Hans")
        formatter.setLocalizedDateFormatFromTemplate("MdHHmm")
        return formatter.string(from: date)
    }

    var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 8) {
                PanelStateView(
                    loading: model.panelLoading[sessionId]?.contains("plans") == true,
                    error: model.panelErrors[sessionId]?["plans"],
                    empty: rows.isEmpty,
                    emptyText: "这个项目还没有计划文件。")
                ForEach(Array(rows.enumerated()), id: \.offset) { _, row in
                    planRow(row)
                }
            }
            .padding(12)
        }
        .refreshable {
            // Explicit user refresh: revalidate the list AND bypass the
            // stamp for the currently expanded body (D).
            await model.loadPlansPanel(sessionId: sessionId, force: true)
            if let selected {
                await model.loadPlanText(sessionId: sessionId, name: selected, force: true)
            }
        }
        .onAppear {
            if selected == nil, let initialSelection {
                selected = initialSelection
            }
        }
    }

    @ViewBuilder
    private func planRow(_ row: JSONValue) -> some View {
        let name = row.text("name") ?? ""
        let open = selected == name
        VStack(alignment: .leading, spacing: 6) {
            Button {
                selected = open ? nil : name
                // The body load is the stamp-keyed .task of the expanded
                // pane — one trigger, no duplicate RPC paths.
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: "doc.text")
                    VStack(alignment: .leading, spacing: 2) {
                        Text(name)
                            .font(.system(size: DSTheme.Font.base, weight: .medium))
                            .foregroundStyle(DSTheme.ink(scheme))
                            .lineLimit(1)
                        Text("\(Int(row.num("bytes") ?? 0)) B · \(modifiedText(row.num("modifiedMs") ?? 0))")
                            .font(.system(size: DSTheme.Font.xs))
                            .foregroundStyle(DSTheme.ink4(scheme))
                    }
                    Spacer()
                    Image(systemName: "chevron.right")
                        .rotationEffect(.degrees(open ? 90 : 0))
                }
                .foregroundStyle(DSTheme.ink2(scheme))
                .padding(10)
                .frame(maxWidth: .infinity, minHeight: 44)
                .background(DSTheme.tile(scheme))
                .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.md))
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("plan-row-\(name)")
            if open {
                // The opened body is a detail pane with an explicit
                // 返回列表 (errata §3), replacing the list — not an
                // inline expansion the user can't leave. Body, refresh
                // spinner and error are INDEPENDENT: a background
                // revalidation never hides the body the user is reading.
                VStack(alignment: .leading, spacing: 8) {
                    Button {
                        selected = nil
                    } label: {
                        Label("返回列表", systemImage: "chevron.left")
                            .font(.system(size: DSTheme.Font.sm, weight: .medium))
                            .foregroundStyle(DSTheme.ink2(scheme))
                            .frame(minHeight: 44)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityHint("关闭正文，回到计划列表")
                    if model.panelLoading[sessionId]?.contains("plan:" + name) == true {
                        HStack(spacing: 6) {
                            ProgressView().controlSize(.small)
                            if model.panelData[sessionId]?["plan:" + name] == nil {
                                Text("正在读取…").font(.system(size: DSTheme.Font.xs)).foregroundStyle(.secondary)
                            } else {
                                Text("正在后台刷新…").font(.system(size: DSTheme.Font.xs)).foregroundStyle(.secondary)
                            }
                        }
                        .padding(.top, 2)
                    }
                    if let error = model.panelErrors[sessionId]?["plan:" + name] {
                        Text(error).font(.system(size: DSTheme.Font.sm)).foregroundStyle(.red)
                    }
                    if let text = model.panelData[sessionId]?["plan:" + name]?.text("text") {
                        MarkdownText(text)
                            .padding(10)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(DSTheme.panel(scheme))
                            .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.md))
                    }
                }
                // Stamp-driven revalidation (D): the task id is the
                // plan's CURRENT manifest stamp. Entering/expanding the
                // body reads it once; when a background list refresh
                // observes a changed stamp for the currently expanded
                // plan, the id changes and exactly one plans/read goes
                // out — repeated expand/collapse with an unchanged stamp
                // costs nothing.
                .task(id: "\(name)|\(row.num("modifiedMs") ?? 0)|\(row.num("bytes") ?? 0)") {
                    await model.loadPlanText(sessionId: sessionId, name: name)
                }
            }
        }
    }
}

// MARK: Context and todos

struct ContextPanel: View {
    @ObservedObject var model: AppModel
    let sessionId: String
    /// Tracks "a turn was running" so its END fires exactly one report
    /// refresh — never per-step churn.
    @State private var hadActiveTurn = false
    @State private var hiddenClasses: Set<String> = []
    @Environment(\.colorScheme) private var scheme

    /// The report RPC result directly — no more fabricated packet
    /// wrapper; todos come from the engine (snapshot + workingState/
    /// changed events), never a second RPC (errata §1).
    private var report: JSONValue? { model.panelData[sessionId]?["context"] }
    private var working: Wire.WorkingState? { model.engines[sessionId]?.workingState }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                PanelStateView(
                    loading: model.panelLoading[sessionId]?.contains("context") == true,
                    error: model.panelErrors[sessionId]?["context"],
                    empty: report == nil && working == nil,
                    emptyText: "上下文数据还没有可用快照。")
                // Todos first, then the map — the desktop order
                // (errata §3).
                if let working { todosView(working) }
                if let report { contextReport(report) }
            }
            .padding(12)
        }
        .refreshable { await model.loadContextPanel(sessionId: sessionId, force: true) }
        // Visibility-scoped refreshes only (D): panel entry (the
        // SessionPanelView task), manual pull-to-refresh, and exactly
        // ONE read when a running turn finishes while the panel is
        // visible. No reactive re-reads on engine seq / working-state
        // revision — live engine state already drives the todos itself.
        .onChange(of: model.engines[sessionId]?.activeTurnId != nil, initial: true) { _, running in
            if running {
                hadActiveTurn = true
            } else if hadActiveTurn {
                hadActiveTurn = false
                Task { await model.loadContextPanel(sessionId: sessionId, force: true) }
            }
        }
    }



    private func count(_ value: Double) -> String {
        // Pinned to the product development language (zh_CN): grouping and
        // digits never follow the system locale.
        let f = NumberFormatter()
        f.locale = Locale(identifier: "zh_CN")
        f.numberStyle = .decimal
        return f.string(from: NSNumber(value: value)) ?? "\(value)"
    }

    @ViewBuilder
    private func contextReport(_ report: JSONValue) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("上下文")
                .font(.system(size: 16, weight: .semibold))
            if let error = report.text("predictionError") {
                Text("预测错误：\(error)")
                    .font(.system(size: DSTheme.Font.xs))
                    .foregroundStyle(DSTheme.error(scheme))
            }
            if let map = report["contextMap"], map != .null {
                contextMap(map)
            } else {
                Text("上下文图暂无数据：模型请求尚不可预测或还没有快照。")
                    .font(.system(size: DSTheme.Font.sm))
                    .foregroundStyle(DSTheme.ink3(scheme))
            }
        }
    }

    private func metric(_ label: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label)
                .font(.system(size: DSTheme.Font.xs))
                .foregroundStyle(DSTheme.ink4(scheme))
            Text(value)
                .font(.system(size: DSTheme.Font.sm, weight: .semibold))
                .foregroundStyle(DSTheme.ink(scheme))
                .lineLimit(1)
                .minimumScaleFactor(0.7)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @ViewBuilder
    private func contextMap(_ map: JSONValue) -> some View {
        let classes = (map["classes"]?.array ?? []).map { item in
            MapClassData(
                key: item.text("key") ?? "",
                label: item.text("label") ?? item.text("key") ?? "",
                tokens: UInt64(item.num("tokens") ?? 0),
                items: (item["items"]?.array ?? []).map {
                    MapItemData(
                        name: $0.text("name") ?? "",
                        count: Int($0.num("count") ?? 0),
                        tokens: UInt64($0.num("tokens") ?? 0))
                })
        }
        let visible = classes.filter { !hiddenClasses.contains($0.key) }
        let estimate = map.num("estimate") ?? 0
        let capacity = map.num("capacity") ?? 0
        // The header mirrors the desktop inspector panel: the input
        // prediction as the big number over capacity, the last request's
        // measured input below it, and the last cache read share on the
        // right. Warning/high zones color the number itself, not a label.
        let zone = map.text("zone")
        let estimateColor: Color = zone == "high" ? DSTheme.error(scheme)
            : zone == "warning" ? DSTheme.warning(scheme) : DSTheme.ink(scheme)
        let rawLast = map["last"]
        let lastInput: JSONValue? = rawLast == .null ? nil : rawLast
        let lastActual = lastInput?.num("actualInput")
        let cacheHit: Double? = {
            guard let actual = lastActual, actual > 0,
                  let read = lastInput?.num("cachedRead") else { return nil }
            return read / actual
        }()
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .top, spacing: 12) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("输入预测")
                        .font(.system(size: DSTheme.Font.xs))
                        .foregroundStyle(DSTheme.ink3(scheme))
                    HStack(alignment: .firstTextBaseline, spacing: 2) {
                        Text(count(estimate))
                            .font(.system(size: 22, weight: .semibold))
                            .foregroundStyle(estimateColor)
                        Text("/ \(count(capacity))")
                            .font(.system(size: DSTheme.Font.sm))
                            .foregroundStyle(DSTheme.ink3(scheme))
                    }
                    if lastInput == nil {
                        Text("尚无请求")
                            .font(.system(size: DSTheme.Font.xs))
                            .foregroundStyle(DSTheme.ink4(scheme))
                    } else if let lastActual {
                        Text("上次请求实际输入 \(count(lastActual))")
                            .font(.system(size: DSTheme.Font.xs))
                            .foregroundStyle(DSTheme.ink3(scheme))
                    }
                }
                Spacer()
                VStack(alignment: .trailing, spacing: 2) {
                    Text("上次缓存读取")
                        .font(.system(size: DSTheme.Font.xs))
                        .foregroundStyle(DSTheme.ink3(scheme))
                    Text(cacheHit.map { ContextStatusRender.percent($0) } ?? "未知")
                        .font(.system(size: 22, weight: .semibold))
                        .foregroundStyle(DSTheme.ink(scheme))
                }
            }
            // Desktop geometry 355×170, scaled down proportionally on
            // narrower columns (errata §3) — never overflowing, never
            // hard-clipping.
            GeometryReader { geo in
                let scale = min(1, geo.size.width / 355)
                ContextMapView(classes: visible, used: estimate, window: capacity)
                    .frame(width: 355, height: 170)
                    .scaleEffect(scale, anchor: .topLeading)
                    .frame(width: 355 * scale, height: 170 * scale, alignment: .topLeading)
                    .background(DSTheme.panel(scheme))
                    .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.sm))
                    .frame(maxWidth: .infinity)
            }
            .aspectRatio(355.0 / 170.0, contentMode: .fit)
            .frame(maxWidth: 355)
            legend(classes)
            HStack(spacing: 12) {
                metric("压缩阈值", tokens(map.num("compressAt") ?? 0))
                metric("剩余请求", map.num("headroomRequests").map { "\(Int($0))" } ?? "未知")
            }
            if let series = map["series"]?.array, !series.isEmpty {
                TrendView(values: series.compactMap(\.number))
                    .frame(height: 44)
                Text("最近请求输入趋势")
                    .font(.system(size: DSTheme.Font.xs))
                    .foregroundStyle(DSTheme.ink4(scheme))
            }
        }
    }

    private func legend(_ classes: [MapClassData]) -> some View {
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 96), spacing: 6)], spacing: 6) {
            ForEach(classes, id: \.key) { item in
                Button {
                    if hiddenClasses.contains(item.key) { hiddenClasses.remove(item.key) }
                    else { hiddenClasses.insert(item.key) }
                } label: {
                    HStack(spacing: 5) {
                        Circle()
                            .fill(DSTheme.MapClass.color(item.key, scheme))
                            .frame(width: 8, height: 8)
                        Text(item.label)
                            .font(.system(size: DSTheme.Font.xs))
                            .lineLimit(1)
                        Text(tokens(Double(item.tokens)))
                            .font(.system(size: 10))
                            .foregroundStyle(DSTheme.ink4(scheme))
                    }
                    .padding(.horizontal, 7)
                    .padding(.vertical, 5)
                    .frame(minHeight: 32)
                    .opacity(hiddenClasses.contains(item.key) ? 0.35 : 1)
                    .background(DSTheme.tile(scheme))
                    .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.xs))
                }
                .buttonStyle(.plain)
                .accessibilityHint("点击过滤此类别")
            }
        }
    }

    private func tokens(_ value: Double) -> String {
        if value >= 1000 { return String(format: "%.1fk", value / 1000) }
        return "\(Int(value))"
    }

    @ViewBuilder
    private func todosView(_ working: Wire.WorkingState) -> some View {
        let todos = working.todos
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("上下文待办")
                    .font(.system(size: 16, weight: .semibold))
                Spacer()
                Text("revision \(working.revision)")
                    .font(.system(size: DSTheme.Font.xs))
                    .foregroundStyle(DSTheme.ink4(scheme))
            }
            if todos.isEmpty {
                Text("当前没有待办。")
                    .font(.system(size: DSTheme.Font.sm))
                    .foregroundStyle(DSTheme.ink3(scheme))
            } else {
                ForEach(todos, id: \.id) { todo in
                    HStack(alignment: .top, spacing: 8) {
                        Image(systemName: todoIcon(todo.status.rawValue))
                            .foregroundStyle(todo.status == .done ? DSTheme.success(scheme) : DSTheme.warning(scheme))
                        VStack(alignment: .leading, spacing: 2) {
                            Text(todo.body)
                                .font(.system(size: DSTheme.Font.sm))
                                .foregroundStyle(todo.status == .done ? DSTheme.ink4(scheme) : DSTheme.ink(scheme))
                                // Done items strike through (errata §3).
                                .strikethrough(todo.status == .done)
                            if let when = todo.`when` {
                                Text(todoWhenText(when))
                                    .font(.system(size: DSTheme.Font.xs))
                                    .foregroundStyle(DSTheme.ink4(scheme))
                            }
                        }
                        Spacer()
                        Text(todoStatusText(todo.status))
                            .font(.system(size: DSTheme.Font.xs))
                            .foregroundStyle(DSTheme.ink4(scheme))
                    }
                    .padding(8)
                    .background(DSTheme.tile(scheme))
                    .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.xs))
                    .accessibilityElement(children: .combine)
                    .accessibilityIdentifier("todo-row-\(todo.id)")
                }
            }
        }
    }

    private func todoStatusText(_ status: Wire.TodoStatus) -> String {
        switch status {
        case .open: return "待办"
        case .done: return "已完成"
        case .dropped: return "已放弃"
        }
    }
    private func todoWhenText(_ when: Wire.TodoWhen) -> String {
        switch when {
        case .beforeDelivery: return "交付前"
        case .taskReturned: return "worker 返回后"
        }
    }

    private func todoIcon(_ status: String) -> String {
        switch status {
        case "done": return "checkmark.circle.fill"
        case "dropped": return "xmark.circle"
        default: return "circle"
        }
    }

}

struct ContextMapView: View {
    let classes: [MapClassData]
    let used: Double
    let window: Double
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        GeometryReader { geo in
            let tiles = tilesOf(
                classes: classes, used: used, window: window,
                W: geo.size.width, H: geo.size.height)
            ZStack(alignment: .topLeading) {
                ForEach(tiles, id: \.key) { tile in
                    Rectangle()
                        // Desktop tiles are LOW-SATURATION washes with a
                        // hairline seam, ink text — not 82% saturated
                        // slabs with black text (errata §3).
                        .fill(tile.free
                              ? DSTheme.tile(scheme)
                              : DSTheme.MapClass.color(tile.kind, scheme).opacity(scheme == .dark ? 0.34 : 0.22))
                        .overlay(alignment: .topLeading) {
                            if tile.w > 40 && tile.h > 22 {
                                Text(tileLabel(tile))
                                    .font(.system(size: 9, weight: .medium))
                                    .foregroundStyle(tile.free ? DSTheme.ink4(scheme) : DSTheme.ink2(scheme))
                                    .lineLimit(2)
                                    .padding(3)
                            }
                        }
                        .overlay(
                            Rectangle().stroke(DSTheme.bg(scheme), lineWidth: 0.5)
                        )
                        .frame(width: max(0, tile.w), height: max(0, tile.h))
                        .offset(x: tile.x, y: tile.y)
                }
            }
        }
        .accessibilityLabel("上下文组成图")
    }

    private func tileLabel(_ tile: Tile) -> String {
        if tile.free { return "空闲" }
        if let item = tile.item { return item.name }
        if tile.its.count > 1 { return "条目数：\(tile.its.count)" }
        return tile.its.first?.name ?? tile.kind
    }
}

struct TrendView: View {
    let values: [Double]
    @Environment(\.colorScheme) private var scheme
    var body: some View {
        GeometryReader { geo in
            let maxValue = max(values.max() ?? 1, 1)
            HStack(alignment: .bottom, spacing: 2) {
                ForEach(Array(values.enumerated()), id: \.offset) { _, value in
                    RoundedRectangle(cornerRadius: 1)
                        .fill(DSTheme.ink3(scheme).opacity(0.75))
                        .frame(height: max(2, geo.size.height * CGFloat(value / maxValue)))
                }
            }
        }
        .accessibilityLabel("最近请求趋势")
    }
}

// MARK: Memory

struct MemoryPanel: View {
    @ObservedObject var model: AppModel
    let sessionId: String
    /// Test/preview support: opens one entry body without user input.
    var initialOpenRef: String? = nil
    @State private var search = ""
    @State private var openRef: String?
    @Environment(\.colorScheme) private var scheme

    private var entries: [JSONValue] {
        // An active query reads its own query-scoped cache key — the
        // plain list cache is never overwritten by search results (§6.2).
        let trimmed = search.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty,
           let found = model.panelData[sessionId]?["memory:search:" + trimmed] {
            return found["entries"]?.array ?? []
        }
        return model.panelData[sessionId]?["memory"]?["entries"]?.array ?? []
    }

    var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 8) {
                HStack {
                    Image(systemName: "magnifyingglass")
                    TextField("搜索本项目记忆", text: $search)
                        .noAutocapitalization()
                        .autocorrectionDisabled()
                        .submitLabel(.search)
                        .onSubmit {
                            Task { await model.searchMemoryPanel(sessionId: sessionId, query: search) }
                        }
                    if !search.isEmpty {
                        Button("清除") {
                            search = ""
                            Task { await model.loadMemoryPanel(sessionId: sessionId) }
                        }
                        .font(.system(size: DSTheme.Font.xs))
                        .frame(minHeight: 32)
                    }
                }
                .padding(.horizontal, 10)
                .frame(minHeight: 44)
                .background(DSTheme.tile(scheme))
                .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.md))

                PanelStateView(
                    loading: model.panelLoading[sessionId]?.contains("memory") == true,
                    error: model.panelErrors[sessionId]?["memory"],
                    empty: entries.isEmpty,
                    emptyText: "这个项目还没有记忆条目。")
                ForEach(groupOrder, id: \.title) { group in
                    let rows = entries.filter {
                        group.kinds.contains($0.text("kind") ?? "")
                            && (group.onlyActive == nil
                                || ($0.text("status") == "active") == group.onlyActive!)
                    }
                    if !rows.isEmpty {
                        Text(group.title)
                            .font(.system(size: DSTheme.Font.sm, weight: .semibold))
                            .foregroundStyle(DSTheme.ink3(scheme))
                            .padding(.top, 6)
                        ForEach(Array(rows.enumerated()), id: \.offset) { _, row in
                            memoryRow(row)
                        }
                    }
                }
            }
            .padding(12)
        }
        .refreshable { await model.loadMemoryPanel(sessionId: sessionId, force: true) }
        .onAppear {
            if openRef == nil, let initialOpenRef {
                openRef = initialOpenRef
                Task { await model.loadMemoryEntry(sessionId: sessionId, ref: initialOpenRef) }
            }
        }
        .onChange(of: model.staleMemoryCache.contains(sessionId)) { _, stale in
            // Exactly one refresh on a subscription break while the
            // panel is visible — never a manual exit/re-enter dance.
            if stale {
                Task { await model.loadMemoryPanel(sessionId: sessionId) }
            }
        }
    }

    /// Desktop MemoryTab groups PLUS the pending/processed split the
    /// desktop implies with its accept/revoke actions: an active proposal
    /// is 待决, anything else is 已处理 (errata §3). Everything is
    /// read-only here — the phone exposes no accept/revoke management
    /// (errata §1 fixed buttons list).
    private var groupOrder: [(title: String, kinds: [String], onlyActive: Bool?, warningTint: Bool)] {
        [
            ("规则与经验", ["user_rule", "lesson"], nil, false),
            ("事实", ["fact"], nil, false),
            ("流程", ["procedure"], nil, false),
            ("待决提案", ["proposal"], true, true),
            ("已处理的提案", ["proposal"], false, false),
        ]
    }

    @ViewBuilder
    private func memoryRow(_ row: JSONValue) -> some View {
        let ref = row.text("ref") ?? row.text("reference") ?? ""
        let open = openRef == ref
        VStack(alignment: .leading, spacing: 6) {
            Button {
                openRef = open ? nil : ref
                if !open {
                    Task { await model.loadMemoryEntry(sessionId: sessionId, ref: ref) }
                }
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: kindIcon(row.text("kind") ?? ""))
                        .foregroundStyle(DSTheme.ink3(scheme))
                    VStack(alignment: .leading, spacing: 2) {
                        Text(row.text("title") ?? ref)
                            .font(.system(size: DSTheme.Font.base, weight: .medium))
                            .foregroundStyle(DSTheme.ink(scheme))
                            .multilineTextAlignment(.leading)
                        Text(shortRef(ref))
                            .font(.system(size: 10, design: .monospaced))
                            .foregroundStyle(DSTheme.ink4(scheme))
                            .lineLimit(1)
                    }
                    Spacer()
                    Text(row.text("status") == "active" ? "有效" : "失效")
                        .font(.system(size: DSTheme.Font.xs))
                        .foregroundStyle(row.text("status") == "active" ? DSTheme.success(scheme) : DSTheme.ink4(scheme))
                    Image(systemName: "chevron.right")
                        .rotationEffect(.degrees(open ? 90 : 0))
                }
                .padding(10)
                .frame(maxWidth: .infinity, minHeight: 44)
                .background(DSTheme.tile(scheme))
                .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.md))
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("memory-row-\(ref)")

            if open {
                // Body, spinner and error are independent: a background
                // refresh never hides the entry being read.
                if model.panelLoading[sessionId]?.contains("memory:" + ref) == true {
                    HStack(spacing: 6) {
                        ProgressView().controlSize(.small)
                        if model.panelData[sessionId]?["memory:" + ref] == nil {
                            Text("正在读取…").font(.system(size: DSTheme.Font.xs)).foregroundStyle(.secondary)
                        } else {
                            Text("正在后台刷新…").font(.system(size: DSTheme.Font.xs)).foregroundStyle(.secondary)
                        }
                    }
                    .padding(.top, 2)
                }
                if let error = model.panelErrors[sessionId]?["memory:" + ref] {
                    Text(error).font(.system(size: DSTheme.Font.sm)).foregroundStyle(.red)
                }
                if let detail = model.panelData[sessionId]?["memory:" + ref] {
                    VStack(alignment: .leading, spacing: 6) {
                        if let body = detail.text("body"), !body.isEmpty {
                            MarkdownText(body)
                        }
                        if let updated = detail.text("updated") {
                            Text("更新：\(updated)")
                                .font(.system(size: DSTheme.Font.xs))
                                .foregroundStyle(DSTheme.ink4(scheme))
                        }
                    }
                    .padding(10)
                    .background(DSTheme.panel(scheme))
                    .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.md))
                }
            }
        }
    }

    private func kindIcon(_ kind: String) -> String {
        switch kind {
        case "user_rule": return "checklist"
        case "lesson": return "lightbulb"
        case "fact": return "info.circle"
        case "procedure": return "list.number"
        case "proposal": return "doc.badge.plus"
        default: return "brain"
        }
    }
    private func shortRef(_ ref: String) -> String {
        ref.components(separatedBy: ":").last ?? ref
    }
}


private extension View {
    /// `.textInputAutocapitalization` is UIKit-only; macOS builds (the
    /// driver paths share these sources) need a platform guard
    /// (errata §4).
    @ViewBuilder
    func noAutocapitalization() -> some View {
        #if canImport(UIKit)
        self.textInputAutocapitalization(.never)
        #else
        self
        #endif
    }
}

import SwiftUI
import UserNotifications
import RuagentCore

/// Plan §7.1 screens: pair → NavigationStack(projects → sessions →
/// chat + worker-question sheet) + settings. ≥44pt targets, VoiceOver
/// labels, lists only update badges (no jumps).
public struct RootView: View {
    @ObservedObject var model: AppModel

    public init(model: AppModel) {
        self.model = model
    }

    public var body: some View {
        switch model.phase {
        case .unpaired, .pairingWaitingApproval:
            PairView(model: model)
        case .restoring, .connected, .unreachable:
            NavigationStack {
                ProjectListView(model: model)
                    .navigationTitle("项目")
                    .toolbar {
                        ToolbarItem(placement: .primaryAction) {
                            NavigationLink("连接") {
                                SettingsView(model: model)
                            }
                            .accessibilityLabel("连接与设备设置")
                        }
                    }
            }
        }
    }
}

// MARK: pairing

struct PairView: View {
    @ObservedObject var model: AppModel
    @State private var host = ""
    @State private var code = ""
    @State private var showScanner = false

    var body: some View {
        Form {
            Section("服务器") {
                TextField("mac.tailnet-xxxx.ts.net", text: $host)
                    .textContentType(.URL)
                    .autocorrectionDisabled()
                    #if os(iOS)
                    .keyboardType(.URL)
                    .ruagentNoAutocapitalization()
                    #endif
                    .accessibilityLabel("Mac 主机名")
            }
            Section("配对码（桌面“设备与访问”页生成，10 分钟有效）") {
                TextField("inviteId:secret", text: $code)
                    .autocorrectionDisabled()
                    #if os(iOS)
                    .ruagentNoAutocapitalization()
                    #endif
                    .accessibilityLabel("配对码")
                #if os(iOS)
                Button("扫码配对") { showScanner = true }
                    .frame(minHeight: 44)
                    .accessibilityHint("打开相机读取配对二维码")
                #endif
            }
            if model.phase == .pairingWaitingApproval {
                Label("等待桌面批准…", systemImage: "hourglass")
                    .accessibilityLabel("等待桌面批准")
                // Leaving/cancelling while waiting must free the
                // server-side pending redeem NOW — not sit for the
                // full ten-minute invite TTL.
                Button("取消配对", role: .cancel) { model.cancelPairing() }
                    .frame(minHeight: 44)
                    .accessibilityHint("断开待批准的配对请求")
            }
            if let error = model.lastError {
                Text(error).foregroundStyle(.red)
            }
            Button("配对") {
                guard let pairing = PairingString(code) else {
                    model.lastError = "配对码格式是 inviteId:secret"
                    return
                }
                Task { await model.pair(host: host, pairing: pairing) }
            }
            .frame(minHeight: 44)
            .disabled(code.isEmpty || model.phase == .pairingWaitingApproval)
            .accessibilityHint("向 Mac 请求设备授权")
        }
        .navigationTitle("配对")
        #if os(iOS)
        .sheet(isPresented: $showScanner) {
            QRScannerSheet { scanned in
                if let pairing = PairingString(scanned) {
                    code = scanned
                    if let scannedHost = pairing.host, host.isEmpty {
                        host = scannedHost
                    }
                }
            }
        }
        #endif
    }
}

#if os(iOS)
import AVFoundation

/// QR scan over AVCaptureSession. Camera permission is declared via
/// `NSCameraUsageDescription` in the app target's Info.plist; this code
/// never runs headless (no camera/simulator access in CI).
struct QRScannerSheet: View {
    var onCode: (String) -> Void
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            QRScannerRepresentable(onCode: { code in
                dismiss()
                onCode(code)
            })
            .navigationTitle("扫码配对")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("关闭") { dismiss() }
                }
            }
        }
    }
}

struct QRScannerRepresentable: UIViewControllerRepresentable {
    var onCode: (String) -> Void

    func makeUIViewController(context: Context) -> QRScannerController {
        let controller = QRScannerController()
        controller.onCode = onCode
        return controller
    }

    func updateUIViewController(_ uiViewController: QRScannerController, context: Context) {}
}

final class QRScannerController: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
    var onCode: ((String) -> Void)?
    private let captureSession = AVCaptureSession()
    private var previewLayer: AVCaptureVideoPreviewLayer?
    private var fired = false

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .black
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .authorized: configure()
        case .notDetermined:
            AVCaptureDevice.requestAccess(for: .video) { [weak self] granted in
                DispatchQueue.main.async {
                    if granted { self?.configure() } else { self?.showDenied() }
                }
            }
        default: showDenied()
        }
    }

    private func configure() {
        guard let device = AVCaptureDevice.default(for: .video),
              let input = try? AVCaptureDeviceInput(device: device),
              captureSession.canAddInput(input)
        else { showDenied(); return }
        captureSession.addInput(input)
        let output = AVCaptureMetadataOutput()
        guard captureSession.canAddOutput(output) else { showDenied(); return }
        captureSession.addOutput(output)
        output.setMetadataObjectsDelegate(self, queue: .main)
        output.metadataObjectTypes = [.qr]
        let layer = AVCaptureVideoPreviewLayer(session: captureSession)
        layer.videoGravity = .resizeAspectFill
        layer.frame = view.bounds
        view.layer.addSublayer(layer)
        previewLayer = layer
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            self?.captureSession.startRunning()
        }
    }

    private func showDenied() {
        let label = UILabel()
        label.text = "需要相机权限才能扫码"
        label.textColor = .white
        label.textAlignment = .center
        label.frame = view.bounds
        view.addSubview(label)
    }

    func metadataOutput(_ output: AVCaptureMetadataOutput,
                        didOutput metadataObjects: [AVMetadataObject],
                        from connection: AVCaptureConnection) {
        guard !fired,
              let object = metadataObjects.first as? AVMetadataMachineReadableCodeObject,
              object.type == .qr,
              let value = object.stringValue
        else { return }
        fired = true
        captureSession.stopRunning()
        onCode?(value)
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        captureSession.stopRunning()
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        previewLayer?.frame = view.bounds
    }
}
#endif

// MARK: projects / sessions

struct ProjectListView: View {
    @ObservedObject var model: AppModel
    /// The validated notification-tap target: project + session, proven
    /// to exist in the verified catalog at consumption time. Navigation
    /// goes straight to the chat — the same destination a row tap
    /// reaches through the session list.
    @State private var routedChat: NotificationChatTarget?

    var body: some View {
        List {
            if let routeError = model.notificationRouteError {
                Label(routeError, systemImage: "bell.slash")
                    .foregroundStyle(.orange)
                    .accessibilityLabel(routeError)
            }
            if case let .unreachable(reason) = model.phase {
                Label(reason, systemImage: "wifi.exclamationmark")
                    .foregroundStyle(.red)
            }
            // Rows are only visible once the project's grant VERIFIED on
            // this connection (T4): same-identity reconnects paint the
            // cached list the moment the fresh project/list answers;
            // unverified entries never expose their sessions/panels.
            ForEach(model.grantedProjects.filter { model.grantVerified.contains($0.key) }, id: \.key) { project in
                NavigationLink {
                    SessionListView(model: model, project: project)
                } label: {
                    HStack {
                        Text(project.displayName)
                        Spacer()
                        if model.unknownProjects.contains(project.key) {
                            // Operations pending against this project
                            // before its list was ever loaded: honestly
                            // unknown, never silently dropped (§8 step 3).
                            Label("结果未知", systemImage: "exclamationmark.triangle")
                                .font(.caption2)
                                .foregroundStyle(.orange)
                                .labelStyle(.titleOnly)
                                .accessibilityLabel("有结果未确认的操作")
                        }
                    }
                }
                .accessibilityLabel("项目 \(project.displayName)，会话数：\(project.sessionCount)")
                // The unknown-outcome badge must be part of the link's
                // accessibility surface itself — VoiceOver users get
                // the same fact sighted users see, not just the row
                // count (§8.3 audit note).
                .accessibilityValue(model.unknownProjects.contains(project.key)
                                    ? "有结果未确认的操作" : "")
            }
        }
        .refreshable { await model.refreshCatalog() }
        .navigationDestination(item: $routedChat) { target in
            ChatView(model: model, projectKey: target.project.key, session: target.session)
        }
        .onChange(of: model.validatedNotificationRoute?.sessionId) { _, _ in
            navigateValidatedRoute()
        }
    }

    /// Navigates to the route the MODEL validated (consumption is
    /// driven by list responses inside the model, never by view
    /// redraws — errata round 5). The view re-verifies nothing: the
    /// published target is already proven.
    private func navigateValidatedRoute() {
        guard let route = model.validatedNotificationRoute,
              let project = model.grantedProjects.first(where: { $0.key == route.projectKey })
        else { return }
        model.validatedNotificationRoute = nil
        routedChat = NotificationChatTarget(project: project, session: route.session)
    }
}

/// navigationDestination needs an Identifiable item; the pair itself is
/// already validated, the wrapper only carries it.
struct NotificationChatTarget: Identifiable, Hashable {
    let project: Wire.ProjectSummary
    let session: Wire.SessionSummary
    var id: String { session.id }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.session.id == rhs.session.id && lhs.project.key == rhs.project.key
    }

    func hash(into hasher: inout Hasher) {
        hasher.combine(session.id)
        hasher.combine(project.key)
    }
}

/// Row-viewport intersection reporting: loaded rows publish their global
/// frame after layout, the list publishes its own viewport frame, and the
/// intersection is computed once per layout pass — never per-row Tasks
/// fired by List's ahead-of-viewport mounting.
private struct SessionRowFrame: Equatable {
    let serial: Int
    let frame: CGRect
    /// Production rows supply the ordinal already known by their lazy row
    /// projection. Independent measurements constructed only from a serial
    /// and frame remain valid; mounted-frame lookup falls back to the real
    /// ordering identity lookup for those entries.
    let ordinal: Int?

    init(serial: Int, frame: CGRect, ordinal: Int? = nil) {
        self.serial = serial
        self.frame = frame
        self.ordinal = ordinal
    }
}

private struct SessionRowFramesKey: PreferenceKey {
    static let defaultValue: [String: SessionRowFrame] = [:]
    static func reduce(value: inout [String: SessionRowFrame], nextValue: () -> [String: SessionRowFrame]) {
        for (id, next) in nextValue() {
            if let current = value[id], current.serial > next.serial {
                continue
            }
            value[id] = next
        }
    }
}

private struct SessionListViewportFrame: Equatable {
    let serial: Int
    let frame: CGRect
}

private struct SessionListViewportKey: PreferenceKey {
    static let defaultValue = SessionListViewportFrame(serial: -1, frame: .zero)
    static func reduce(value: inout SessionListViewportFrame, nextValue: () -> SessionListViewportFrame) {
        let next = nextValue()
        if next.serial >= value.serial {
            value = next
        }
    }
}

struct SessionListView: View {
    @ObservedObject var model: AppModel
    let project: Wire.ProjectSummary
    @StateObject private var directoryScroller: DirectoryScrollController
    @State private var showNew = false

    init(model: AppModel, project: Wire.ProjectSummary) {
        _model = ObservedObject(wrappedValue: model)
        self.project = project
        _directoryScroller = StateObject(wrappedValue: DirectoryScrollController(model: model,
                                                                                 projectKey: project.key))
    }
    /// The session a successful create navigates into (§7.1: 成功创建
    /// 直接进入新对话).
    @State private var createdSession: Wire.SessionSummary?
    /// Fences asynchronous row resolution when this list leaves before
    /// the verified body comes back; re-entry never accepts that late
    /// selection value.
    @State private var navigationEpoch = 0
    /// Serial-tagged global frame of the list viewport and of each mounted
    /// loaded row, refreshed by layout preferences. Visibility is fed once
    /// by a cancellable trailing-edge settle; repeated reports of the same
    /// measured identities neither reset that settle nor re-notify.
    @State private var viewportFrame = SessionListViewportFrame(serial: -1, frame: .zero)
    @State private var rowFrames: [String: SessionRowFrame] = [:]
    @State private var lastFedVisibleRows: Set<String> = []
    @State private var lastFedWindowSerial = -1
    @State private var pendingVisibleRows: Set<String> = []
    @State private var pendingWindowSerial = -1
    @State private var settleTask: Task<Void, Never>?
    /// Identity of this mounted list surface. Reopening the same project
    /// with the same retained value is a valid new claim; stale surfaces
    /// can neither feed rows nor end the newer owner's visibility.
    @State private var surfaceOwner = UUID().uuidString
    /// VoiceOver focus alone governs placeholder loading. Layout,
    /// scrolling and preference updates never mutate this value.
    @AccessibilityFocusState private var focusedSessionID: String?
    @Environment(\.scenePhase) private var scenePhase

    private var ownsCurrentSurface: Bool {
        model.isProjectSurfaceOwner(projectKey: project.key, owner: surfaceOwner)
    }

    private func cancelVisibleRowsSettle() {
        settleTask?.cancel()
        settleTask = nil
        pendingVisibleRows = []
        pendingWindowSerial = -1
    }

    /// Measures only the small mounted-row preference dictionary. Entries
    /// outside the model's current directory-window serial never participate
    /// in the intersection set.
    private func measuredVisibleRows() -> (serial: Int, ids: Set<String>)? {
        let serial = model.directoryLayoutStamps[project.key] ?? -1
        guard serial >= 0,
              viewportFrame.serial == serial else { return nil }
        let ids: Set<String> = Set(rowFrames.compactMap { (id, measured) -> String? in
            guard measured.serial == serial,
                  measured.frame.intersects(viewportFrame.frame),
                  model.sessionSummary(for: id) != nil else { return nil }
            return id
        })
        return (serial, ids)
    }

    /// Aggregates the latest tagged layout measurements into the actual
    /// visible row set and feeds the trailing edge after a short cancellable
    /// settle; only mounted rows that reported a frame (loaded rows —
    /// placeholders never report, so they can never implicitly paginate)
    /// can enter the set.
    private func updateVisibleRows() {
        updateDirectoryScrollGeometry()
        guard ownsCurrentSurface,
              let measurement = measuredVisibleRows() else { return }
        let ids = measurement.ids
        let serial = measurement.serial
        if ids == lastFedVisibleRows, serial == lastFedWindowSerial {
            if ids != pendingVisibleRows || serial != pendingWindowSerial {
                cancelVisibleRowsSettle()
            }
            return
        }
        guard ids != pendingVisibleRows || serial != pendingWindowSerial else { return }
        settleTask?.cancel()
        let owner = surfaceOwner
        pendingVisibleRows = ids
        pendingWindowSerial = serial
        settleTask = Task {
            try? await Task.sleep(nanoseconds: 90_000_000)
            guard !Task.isCancelled,
                  owner == surfaceOwner,
                  ownsCurrentSurface,
                  model.directoryLayoutStamps[project.key] == serial,
                  pendingVisibleRows == ids,
                  pendingWindowSerial == serial else { return }
            lastFedVisibleRows = ids
            lastFedWindowSerial = serial
            settleTask = nil
            model.setVisibleSessionRows(projectKey: project.key, ids: ids)
        }
    }

    /// Finds the foremost mounted missing row at or after the cached boundary
    /// using only the bounded mounted-frame preference dictionary. This keeps
    /// fast flings reading the gap actually intersecting the viewport after
    /// the first boundary has already moved offscreen, without scanning the
    /// directory. When a measurement omitted its ordinal, the authoritative
    /// ordering is consulted only for that mounted id.
    private func foremostVisibleMissingFrame(boundary: SessionDirectoryBoundary,
                                             serial: Int,
                                             viewport: CGRect) -> (id: String, ordinal: Int, frame: CGRect)? {
        var best: (id: String, ordinal: Int?, frame: CGRect)?
        for (id, measured) in rowFrames {
            guard measured.serial == serial,
                  measured.frame.intersects(viewport),
                  model.sessionSummary(for: id) == nil else { continue }
            if let ordinal = measured.ordinal,
               ordinal < boundary.ordinal { continue }
            // Frames without an ordinal participate by geometry alone. Only
            // the single winning id is resolved against the ordering below.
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
            ?? model.sessionOrder[project.key]?.firstIndex(of: best.id)
            ?? -1
        guard ordinal >= boundary.ordinal else { return nil }
        return (best.id, ordinal, best.frame)
    }

    /// Hands only the boundary row and its immediate predecessor to the
    /// scroll-demand controller. Geometry updates never mint input; they only
    /// reprice demand when a real pan, inertia offset or accepted native
    /// VoiceOver scroll subsequently arrives. Sheet occlusion and loss of
    /// surface ownership disallow interaction immediately.
    private func updateDirectoryScrollGeometry() {
        let serial = model.directoryLayoutStamps[project.key] ?? -1
        let allowed = ownsCurrentSurface &&
            !showNew &&
            createdSession == nil &&
            scenePhase == .active
        guard allowed,
              serial >= 0,
              viewportFrame.serial == serial,
              viewportFrame.frame.height > 0,
              let boundary = model.sessionDirectoryBoundaries[project.key] else {
            directoryScroller.updateGeometry(nil,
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
        // Mounted rows are already bounded. Include rows in the near preheated
        // band beyond the visible viewport, and always include the first-gap
        // witness, so the before/after native samples can share that stable
        // row even when the gap itself is not currently visible.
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
        directoryScroller.updateGeometry(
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

    /// VoiceOver browsing of a placeholder enters the shared bounded batch
    /// path. The synchronous focus record is the single source of truth: this
    /// handler validates owner, epoch, grant, sheet and scene, joins any read
    /// already covering the row instead of duplicating it, awaits it BEFORE
    /// re-checking the same focus and its stamped intersecting row, and only
    /// then dispatches for the still-latest uncovered focus. Dispatch uses
    /// the LIVE model boundary, so a lagging published boundary cannot veto
    /// proven demand. A row visible at input never falls back to a point
    /// read, even if it has since moved offscreen; distant explicit focus
    /// keeps its precise point read. Nothing here polls, retries a failed
    /// line or window, or cancels another read.
    private func loadFocusedMissingSession(_ focused: String, owner: String) async -> Bool {
        guard ownsCurrentSurface,
              !showNew,
              createdSession == nil,
              scenePhase == .active,
              model.isProjectSurfaceOwner(projectKey: project.key, owner: owner),
              model.grantVerified.contains(project.key),
              let demand = directoryScroller.focusDemand(for: focused) else { return false }

        // Join the controller's own requested page when one was queued before
        // this handler registered; otherwise join the shared model page or
        // list read when present. Await BEFORE re-checking, and never cancel
        // the joined read. A covered focus is served by the join alone.
        if let task = directoryScroller.inFlightPageTask {
            let covered = directoryScroller.coversInFlight(focused)
            let loaded = await task.value
            if covered {
                if model.sessionSummary(for: focused) != nil { return true }
                if loaded || model.sessionRowError(projectKey: project.key, sessionId: focused) != nil {
                    return false
                }
            } else if let rowRead = model.directoryRowReadTask(sessionId: focused) {
                _ = try? await rowRead.value
                if model.sessionSummary(for: focused) != nil { return true }
                if model.sessionRowError(projectKey: project.key, sessionId: focused) != nil { return false }
            }
        } else if let read = model.directoryPageReadTask(projectKey: project.key) {
            let covered = model.directoryReadCovers(projectKey: project.key, sessionId: focused)
            _ = try? await read.value
            if covered { return model.sessionSummary(for: focused) != nil }
        } else if let list = model.sessionListReadTask(projectKey: project.key) {
            await list.value
        }

        // Re-check the same focus after the join: it must still be the latest
        // demand at the same epoch, still missing and error-free, with the
        // surface, grant, sheet and scene unchanged.
        guard !Task.isCancelled,
              ownsCurrentSurface,
              !showNew,
              createdSession == nil,
              scenePhase == .active,
              model.isProjectSurfaceOwner(projectKey: project.key, owner: owner),
              model.grantVerified.contains(project.key) else {
            return model.sessionSummary(for: focused) != nil
        }
        if model.sessionSummary(for: focused) != nil { return true }
        if model.sessionRowError(projectKey: project.key, sessionId: focused) != nil { return false }
        guard let current = directoryScroller.focusDemand(for: focused),
              current.epoch == demand.epoch else { return false }

        let serial = model.directoryLayoutStamps[project.key] ?? -1
        let measured = rowFrames[focused]
        let intersectsNow = measured?.serial == serial &&
            viewportFrame.serial == serial &&
            measured?.frame.intersects(viewportFrame.frame) == true

        if demand.visibleAtInput {
            // Visibility at input only establishes which serving path is
            // allowed. The row must still intersect the same stamped viewport
            // when dispatch becomes real; a departed visible demand is dead
            // rather than convertible to a hidden point read.
            guard intersectsNow else { return false }
            if let task = directoryScroller.requestFocusedAutomaticPage(sessionId: focused) {
                return await task.value
            }
            return model.sessionSummary(for: focused) != nil
        }

        if intersectsNow {
            if let task = directoryScroller.requestFocusedAutomaticPage(sessionId: focused) {
                return await task.value
            }
            return model.sessionSummary(for: focused) != nil
        }

        // Distant explicit focus: preserved precise point read. Revalidate at
        // the synchronous issue point so supersession never creates a hidden
        // read for a focus that is no longer current.
        guard directoryScroller.focusDemand(for: focused)?.epoch == demand.epoch else { return false }
        await model.loadSession(projectKey: project.key, sessionId: focused)
        return true
    }

    var body: some View {
        let directoryWindowSerial = model.directoryLayoutStamps[project.key] ?? -1

        return List {
            if let listError = model.projectListErrors[project.key] {
                HStack {
                    Label(listError, systemImage: "exclamationmark.triangle")
                        .font(.caption)
                        .foregroundStyle(.orange)
                    Spacer()
                    Button("重试") {
                        Task { await model.retryProjectDirectory(project.key) }
                    }
                    .font(.caption)
                    .frame(minWidth: 44, minHeight: 44)
                }
            }
            ForEach(SessionDirectoryRows(ids: model.grantVerified.contains(project.key) ? (model.sessionOrder[project.key] ?? []) : [])) { row in
                let sessionId = row.id
            if let session = model.sessionSummary(for: sessionId) {
            Button {
                if model.sessionRowError(projectKey: project.key, sessionId: session.id) != nil {
                    navigationEpoch += 1
                    let owner = surfaceOwner
                    Task {
                        guard !Task.isCancelled,
                              model.isProjectSurfaceOwner(projectKey: project.key, owner: owner) else { return }
                        await model.loadSession(projectKey: project.key,
                                                sessionId: session.id)
                    }
                } else {
                    navigationEpoch += 1
                    let epoch = navigationEpoch
                    let owner = surfaceOwner
                    Task {
                        guard !Task.isCancelled,
                              model.isProjectSurfaceOwner(projectKey: project.key, owner: owner),
                              let verified = await model.resolveSessionForNavigation(
                                projectKey: project.key, sessionId: session.id),
                              !Task.isCancelled,
                              model.isProjectSurfaceOwner(projectKey: project.key, owner: owner),
                              verified.id == session.id,
                              epoch == navigationEpoch else { return }
                        createdSession = verified
                    }
                }
            } label: {
                HStack {
                    VStack(alignment: .leading) {
                        // Long titles truncate at the tail within two
                        // lines (§7); VoiceOver reads the full title.
                        Text(session.title.isEmpty ? session.id : session.title)
                            .lineLimit(2)
                            .truncationMode(.tail)
                            .accessibilityLabel(session.title.isEmpty ? session.id : session.title)
                        Text(project.displayName.isEmpty ? project.key : project.displayName)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                        Text(session.updatedAt)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                        if let rowError = model.sessionRowError(projectKey: project.key, sessionId: session.id) {
                            Text(rowError)
                                .font(.caption)
                                .foregroundStyle(.orange)
                                .lineLimit(2)
                        }
                    }
                    Spacer()
                    if session.owner == .heldByOther {
                        Text("他处打开")
                            .font(.caption2)
                            .padding(4)
                            .fixedSize()
                            .background(.gray.opacity(0.2))
                            .clipShape(RoundedRectangle(cornerRadius: 4))
                    }
                    if model.runningSessions.contains(session.id) {
                        Text("运行中")
                            .font(.caption2)
                            .padding(4)
                            .background(.green.opacity(0.2))
                            .clipShape(RoundedRectangle(cornerRadius: 4))
                            .accessibilityLabel("运行中")
                    }
                    if let count = model.questionCount[session.id], count > 0 {
                        Label("\(count)", systemImage: "questionmark.circle")
                            .font(.caption2)
                            .accessibilityLabel("待回答问题数：\(count)")
                    }
                    if model.unknownBySession[session.id]?.isEmpty == false {
                        Label("结果未知", systemImage: "exclamationmark.triangle")
                            .font(.caption2)
                            .foregroundStyle(.orange)
                            .accessibilityLabel("有结果未确认的操作")
                    }
                    if model.unknownCreates[project.key]?.isEmpty == false {
                        Label("创建结果未知", systemImage: "exclamationmark.triangle")
                            .font(.caption2)
                            .foregroundStyle(.orange)
                            .accessibilityLabel("创建结果未确认")
                    }
                }
            }
            // Keep the primary text color on the Button itself so the
            // session title does not inherit the accent color.
            .foregroundStyle(.primary)
            .background(
                GeometryReader { proxy in
                    ZStack {
                        Color.clear
                            .preference(key: SessionRowFramesKey.self,
                                        value: [session.id: SessionRowFrame(serial: directoryWindowSerial,
                                                                            frame: proxy.frame(in: .global),
                                                                            ordinal: row.ordinal)])
                        DirectoryScrollProbe(controller: directoryScroller,
                                             rowId: session.id,
                                             ordinal: row.ordinal,
                                             layoutSerial: directoryWindowSerial)
                    }
                }
            )
            .accessibilityFocused($focusedSessionID, equals: session.id)
            .accessibilityHint(model.sessionRowError(projectKey: project.key, sessionId: session.id) == nil ? "打开会话" : "重新加载会话")
            } else {
                Button {
                    navigationEpoch += 1
                    Task {
                        await model.loadSession(projectKey: project.key,
                                                sessionId: sessionId)
                    }
                } label: {
                    HStack {
                        VStack(alignment: .leading) {
                            Text("会话尚未加载")
                                .font(.body)
                            Text(sessionId)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                            if let rowError = model.sessionRowError(projectKey: project.key, sessionId: sessionId) {
                                Text(rowError)
                                    .font(.caption)
                                    .foregroundStyle(.orange)
                                    .lineLimit(2)
                            }
                        }
                        Spacer()
                        if model.unknownBySession[sessionId]?.isEmpty == false {
                            Label("结果未知", systemImage: "exclamationmark.triangle")
                                .font(.caption2)
                                .foregroundStyle(.orange)
                                .accessibilityLabel("有结果未确认的操作")
                        }
                    }
                }
                .foregroundStyle(.primary)
                .frame(minHeight: 44)
                .background(
                    GeometryReader { proxy in
                        ZStack {
                            Color.clear
                                .preference(key: SessionRowFramesKey.self,
                                            value: [sessionId: SessionRowFrame(serial: directoryWindowSerial,
                                                                               frame: proxy.frame(in: .global),
                                                                               ordinal: row.ordinal)])
                            DirectoryScrollProbe(controller: directoryScroller,
                                                 rowId: sessionId,
                                                 ordinal: row.ordinal,
                                                 layoutSerial: directoryWindowSerial)
                        }
                    }
                )
                .accessibilityLabel("会话 \(sessionId) 尚未加载，点按加载")
                .accessibilityFocused($focusedSessionID, equals: sessionId)
            }
            }
            if model.grantVerified.contains(project.key),
               model.projectListErrors[project.key] == nil,
               model.sessionDirectoryComplete[project.key] == false,
               model.sessionOrder[project.key]?.isEmpty == false {
                Button {
                    Task { await model.loadMoreSessions(projectKey: project.key) }
                } label: {
                    HStack {
                        Spacer()
                        Text("加载更多会话")
                        Spacer()
                    }
                }
                .frame(minHeight: 44)
                .accessibilityLabel("加载更多会话")
            }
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
            _ = directoryScroller.voiceOverScrollAction(mapped)
        }
        #endif
        .background(
            GeometryReader { proxy in
                Color.clear
                    .preference(key: SessionListViewportKey.self,
                                value: SessionListViewportFrame(serial: directoryWindowSerial,
                                                                frame: proxy.frame(in: .global)))
            }
        )
        .onPreferenceChange(SessionListViewportKey.self) { frame in
            guard frame.serial >= 0,
                  frame.serial == model.directoryLayoutStamps[project.key],
                  frame.serial >= viewportFrame.serial else { return }
            viewportFrame = frame
            updateVisibleRows()
        }
        .onPreferenceChange(SessionRowFramesKey.self) { frames in
            guard ownsCurrentSurface,
                  let currentSerial = model.directoryLayoutStamps[project.key],
                  currentSerial >= 0 else { return }
            let currentFrames = frames.filter { $0.value.serial == currentSerial }
            // A preference delivery composed entirely of pre-layout geometry
            // must not erase newer measurements. Empty deliveries still clear
            // the rows because they mean nothing remains mounted.
            guard !currentFrames.isEmpty || frames.isEmpty else { return }
            rowFrames = currentFrames
            updateVisibleRows()
        }
        .onChange(of: showNew) { _ in
            updateDirectoryScrollGeometry()
        }
        .onChange(of: createdSession) { _ in
            updateDirectoryScrollGeometry()
        }
        .onChange(of: scenePhase) { _ in
            updateDirectoryScrollGeometry()
        }
        .onChange(of: model.sessionDirectoryBoundaries[project.key]) { _ in
            updateDirectoryScrollGeometry()
        }
        .onChange(of: focusedSessionID) { focused in
            directoryScroller.focusChanged(sessionId: focused)
            guard ownsCurrentSurface,
                  let focused,
                  model.sessionSummary(for: focused) == nil else { return }
            let owner = surfaceOwner
            Task {
                _ = await loadFocusedMissingSession(focused, owner: owner)
            }
        }
        .navigationTitle(project.displayName)
        .navigationDestination(item: $createdSession) { created in
            ChatView(model: model, projectKey: project.key, session: created)
        }
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button("新建会话") { showNew = true }
                    .frame(minWidth: 44, minHeight: 44)
            }
        }
        .sheet(isPresented: $showNew) {
            NewSessionSheet(model: model, project: project, createdSession: $createdSession)
        }
        .onAppear {
            // Claim and mark the visible demand synchronously before any
            // asynchronous read can resolve; a same-value reopen simply
            // re-establishes this live surface as the current owner.
            model.claimProjectSurface(projectKey: project.key, owner: surfaceOwner)
            // A persisted create draft or an unanswered create for this
            // project reopens the sheet instead of silently duplicating.
            if let draft = model.createDraft(for: project.key),
               !draft.text.isEmpty || !draft.pending.isEmpty {
                showNew = true
            }
        }
        .task {
            // §3 可见生命周期: the list screen being on screen is what
            // makes the catalog read this project — open the entry read
            // and mark visibility; disappearing ends it (no monotonic
            // "opened once = read forever"). The synchronous owner claim
            // above already set the visible demand; each awaited step is
            // re-gated because cancellation or disposal can occur while
            // the prior read is suspended.
            let owner = surfaceOwner
            guard !Task.isCancelled,
                  model.isProjectSurfaceOwner(projectKey: project.key, owner: owner) else { return }
            await model.openProject(project.key)
            guard !Task.isCancelled,
                  model.isProjectSurfaceOwner(projectKey: project.key, owner: owner) else { return }
            await model.loadProjectConfig(project.key)
        }
        .onDisappear {
            navigationEpoch += 1
            directoryScroller.detach()
            cancelVisibleRowsSettle()
            // Owner-scoped synchronous exit: a disposed surface clears only
            // its own rows and demand, never a newer surface that reclaimed
            // this project during the same or a later appearance.
            guard model.isProjectSurfaceOwner(projectKey: project.key, owner: surfaceOwner) else { return }
            lastFedVisibleRows = []
            lastFedWindowSerial = -1
            rowFrames = [:]
            viewportFrame = SessionListViewportFrame(serial: -1, frame: .zero)
            model.setVisibleSessionRows(projectKey: project.key, ids: [])
            model.endProjectSurface(projectKey: project.key, owner: surfaceOwner)
        }
        .refreshable { await model.refreshCatalog() }
    }
}

/// Identity-stable lifetime token of one sheet instance: @State resets
/// with the view, this reference does not — the in-flight create's
/// completion can still tell whether the surface it would navigate is
/// alive (§8.3 创建结果交给仍在的发起视图或释放订阅).
final class SheetLifetime {
    var dismissed = false
    /// Set only by a successful handoff, before dismissal, so no late
    /// operation can reuse this sheet's navigation binding.
    var closed = false
}

/// New session = first prompt + optional model pick (§5.2: the create
/// carries the prompt; there is no empty session). Manual re-send after
/// an unknown result needs confirmation — a retry creates a SECOND
/// session, so the button spells it out.
struct NewSessionSheet: View {
    @ObservedObject var model: AppModel
    let project: Wire.ProjectSummary
    /// Bound to the parent list — a confirmed create pushes the new
    /// session's chat.
    @Binding var createdSession: Wire.SessionSummary?
    @Environment(\.dismiss) private var dismiss
    @Environment(\.colorScheme) private var colorScheme
    @State private var prompt = ""
    /// The linked model+effort selection — model changes reset the
    /// effort pick inside the same production logic the tests drive.
    @State private var selection = EffortSelection()
    /// Validation surface for a config-refresh-invalidated pick: the
    /// submit refuses and the user re-picks — never a silent fallback.
    @State private var selectionProblem: EffortSelection.ValidationProblem?
    /// In-flight create — the button stays disabled so a double-tap
    /// cannot fire a second `session/create`.
    @State private var creating = false
    /// The SPECIFIC pending op awaiting resend confirmation — never
    /// `.first` of the list (each row confirms its own op, §8.3).
    @State private var confirmOp: PendingOp?
    /// Identity-stable dismissal fact of THIS sheet instance: a create
    /// completing after the sheet (or the whole list screen) is gone
    /// must never navigate into the dead binding nor leak the
    /// subscription — the model settles the reply facts and releases
    /// the create owner instead of handing it to a closed surface
    /// (§8.3: 成功晚回不导航已关掉的 sheet).
    @State private var lifetime = SheetLifetime()
    /// Targeted recovery reads already running for exact recovery items.
    @State private var recoveryReads: Set<String> = []
    /// Accepted creates whose read produced no confirmation and whose create
    /// owner must be released if this sheet closes before a later handoff.
    @State private var unhandedRecoveryIds: Set<String> = []

    /// One explicit navigation operation at a time for this sheet: a fresh
    /// create, a confirmed resend, or one targeted recovery read.
    private var operationRunning: Bool {
        creating || !recoveryReads.isEmpty
    }

    /// The exact accepted create recovery for the prompt currently in the
    /// composer. It blocks a fresh create until explicitly dismissed; only
    /// non-gone items offer the targeted [C] reread row.
    private var promptRecovery: AppModel.CreateRecovery? {
        model.createRecoveries(for: project.key).first {
            $0.prompt == prompt
        }
    }

    var body: some View {
        NavigationStack {
            Form {
                if let config = model.projectModels[project.key], !config.models.isEmpty {
                    modelPicker(config)
                    effortPicker(config)
                }
                // The refusal surface lives OUTSIDE the config branch:
                // a missing/emptied config is exactly when the block
                // fires, so the error must not depend on the config
                // being present. A reset entry clears the stale picks
                // back to a clean 项目默认 state.
                if let problem = selectionProblem {
                    VStack(alignment: .leading, spacing: 8) {
                        Text(problemText(problem))
                            .font(.system(size: DSTheme.Font.xs))
                            .foregroundStyle(DSTheme.error(colorScheme))
                        Button("重置为项目默认") {
                            selection.resetToDefault()
                            selectionProblem = nil
                        }
                        .font(.system(size: DSTheme.Font.xs))
                        .accessibilityLabel("重置为项目默认")
                    }
                }
                Section("首条消息（会话随发送创建）") {
                    TextEditor(text: $prompt)
                        .frame(minHeight: 120)
                        .accessibilityLabel("首条消息")
                }
                let recoveries = model.createRecoveries(for: project.key)
                if !recoveries.isEmpty {
                    Section {
                        ForEach(recoveries) { recovery in
                            VStack(alignment: .leading, spacing: 8) {
                                Label("创建已受理：\(recovery.prompt)",
                                      systemImage: recovery.gone ? "slash.circle" : "exclamationmark.triangle")
                                    .font(.caption)
                                    .foregroundStyle(recovery.gone ? Color.secondary : Color.orange)
                                Text("会话 ID：\(recovery.sessionId)")
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                                if let serverError = recovery.serverError {
                                    Text("服务端结果：\(serverError)")
                                        .font(.caption2)
                                        .foregroundStyle(.orange)
                                }
                                if recovery.gone {
                                    Text("定向读取为空：该会话目录已确认不存在，不会重发创建。")
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                } else if let readError = recovery.readError {
                                    Text("定向读取失败：\(readError)")
                                        .font(.caption2)
                                        .foregroundStyle(DSTheme.error(colorScheme))
                                } else if recovery.rowAvailable {
                                    Text("已读到服务端会话摘要；打开前只会再次定向读取该会话。")
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                } else {
                                    Text("已受理，但服务端摘要尚未读到。")
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                }
                                HStack {
                                    Spacer()
                                    if !recovery.gone {
                                        Button(recovery.rowAvailable ? "读取并打开" : "重新读取") {
                                            startRecoveryRead(recovery)
                                        }
                                        .disabled(operationRunning)
                                        .frame(minWidth: 44, minHeight: 44)
                                    }
                                    Button("忽略") {
                                        unhandedRecoveryIds.remove(recovery.id)
                                        model.dismissCreateRecovery(recovery)
                                    }
                                    .frame(minWidth: 44, minHeight: 44)
                                }
                            }
                        }
                    } footer: {
                        Text("这些创建已被服务端受理；恢复操作只读取已返回的会话 ID，绝不会重新创建会话。")
                    }
                }
                if let ops = model.unknownCreates[project.key], !ops.isEmpty {
                    Section {
                        ForEach(ops) { op in
                            if model.inFlight.contains(op.id) {
                                HStack {
                                    Label("创建中…", systemImage: "paperplane")
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                    Spacer()
                                    Button("放弃") {
                                        model.discardPending(op: op, projectKey: project.key)
                                    }.frame(minWidth: 44, minHeight: 44)
                                }
                            } else {
                                HStack {
                                    Label("上次创建结果未知：\(op.text ?? "")",
                                          systemImage: "exclamationmark.triangle")
                                        .font(.caption)
                                        .foregroundStyle(.orange)
                                    Spacer()
                                    Button("重发") { confirmOp = op }
                                        .disabled(operationRunning)
                                        .frame(minWidth: 44, minHeight: 44)
                                    Button("放弃") {
                                        model.discardPending(op: op, projectKey: project.key)
                                    }.frame(minWidth: 44, minHeight: 44)
                                }
                            }
                        }
                    } footer: {
                        Text("若上次创建实际已受理，重发会产生第二个会话。")
                    }
                }
            }
            .onAppear {
                if let draft = model.createDraft(for: project.key), prompt.isEmpty {
                    prompt = draft.text
                }
            }
            .onChange(of: prompt) { _, value in
                model.saveCreateDraft(projectKey: project.key, text: value)
            }
            .alert("确认重发创建？", isPresented: Binding(
                get: { confirmOp != nil },
                set: { if !$0 { confirmOp = nil } }
            )) {
                Button("重发", role: .destructive) {
                    guard let op = confirmOp else { return }
                    confirmResend(op)
                }
                Button("取消", role: .cancel) { confirmOp = nil }
            } message: {
                Text("该次创建（\(confirmOp?.text ?? "")）未收到响应；若它实际已受理，重发会新建第二个会话。将按其保存的模型与原文重发。")
            }
            .navigationTitle("新建会话")
            .onDisappear {
                lifetime.dismissed = true
                // A nil create/read result has no confirmation object through
                // which the session id can later be released. The exact new
                // recovery recorded by the create task is therefore abandoned
                // here when the sheet closes before any handoff.
                for recoveryId in unhandedRecoveryIds {
                    if let recovery = model.createRecoveries(for: project.key).first(where: {
                        $0.id == recoveryId
                    }) {
                        model.abandonCreatedSession(recovery.sessionId)
                    }
                }
            }
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("取消") {
                        lifetime.dismissed = true
                        dismiss()
                    }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("创建并发送") { attemptSubmit() }
                    .disabled(operationRunning || promptRecovery != nil || prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }
        }
    }

    /// Targeted reread for one accepted create. Keeping the task outside the
    /// row's ViewBuilder closure avoids deep conditional-builder type checking.
    private func startRecoveryRead(_ recovery: AppModel.CreateRecovery) {
        guard !lifetime.dismissed,
              !lifetime.closed,
              !operationRunning,
              !recoveryReads.contains(recovery.id) else { return }
        recoveryReads.insert(recovery.id)
        let lifetime = self.lifetime
        Task {
            defer { recoveryReads.remove(recovery.id) }
            let confirmation = await model.retryCreatedSessionRead(recovery)
            guard let confirmation else {
                if lifetime.dismissed || lifetime.closed {
                    model.abandonCreatedSession(recovery.sessionId)
                } else {
                    unhandedRecoveryIds.insert(recovery.id)
                }
                return
            }
            unhandedRecoveryIds.remove(recovery.id)
            if lifetime.dismissed || lifetime.closed {
                model.abandonCreatedSession(confirmation.sessionId)
                return
            }
            enterCreatedSession(confirmation)
        }
    }

    /// Confirmed resend of the exact pending operation. Its accepted-create
    /// recovery is keyed by that same operation id, so there is no collection
    /// baseline or prompt search involved in finding it.
    private func confirmResend(_ op: PendingOp) {
        confirmOp = nil
        guard !lifetime.dismissed, !lifetime.closed, !operationRunning else { return }
        creating = true
        let lifetime = self.lifetime
        Task {
            // The resend's OWN confirmation decides — never the global
            // most-recent create: an overlapping create A confirming
            // meanwhile must not navigate THIS sheet (§8.3a).
            let confirmation = await model.resend(op: op, projectKey: project.key)
            creating = false
            guard let confirmation else {
                // Failed or unconfirmed: the sheet stays with its own pending
                // record and error. If this exact op was accepted but its row
                // read could not complete, remember that exact recovery so
                // closing before handoff releases its create owner.
                if let recovery = model.createRecoveries[op.id], !recovery.gone {
                    if lifetime.dismissed || lifetime.closed {
                        model.abandonCreatedSession(recovery.sessionId)
                    } else {
                        unhandedRecoveryIds.insert(recovery.id)
                    }
                }
                return
            }
            if lifetime.dismissed || lifetime.closed {
                model.abandonCreatedSession(confirmation.sessionId)
                return
            }
            enterCreatedSession(confirmation)
        }
    }

    /// Button entry: the unknown-create dedupe gate first, then the
    /// consolidated submission. Kept out of the view builder closure —
    /// the small steps keep the type checker honest.
    private func attemptSubmit() {
        guard !lifetime.dismissed, !lifetime.closed, !operationRunning else { return }
        // The emptiness check trims; the PROMPT ITSELF goes out
        // verbatim (§原文不改空白).
        guard !prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        else { return }
        // An accepted recovery for this exact prompt blocks creation until
        // explicitly dismissed. A non-gone one's only continuation is its
        // targeted [sessionId] reread; a gone one is never navigable or
        // recreatable from unchanged text.
        guard promptRecovery == nil else { return }
        // The SAME prompt already has a pending create: unknown ops
        // route to the explicit resend confirmation; in-flight ones
        // are still on their way and must never be duplicated.
        guard let match = model.unknownCreates[project.key]?.first(where: {
            $0.kind == .sessionCreate && $0.text == prompt
        }) else {
            attemptCreate()
            return
        }
        if !model.inFlight.contains(match.id) {
            confirmOp = match
        }
    }

    /// The single create path: decide once via the consolidated
    /// production submission — blocked refuses with the visible error,
    /// untouched sends no model key, payload sends exactly what the
    /// selection resolved.
    private func attemptCreate() {
        guard !lifetime.dismissed, !lifetime.closed, !operationRunning else { return }
        let decision = submission()
        if case let .blocked(problem) = decision {
            selectionProblem = problem
            return
        }
        selectionProblem = nil
        let payload: Wire.DraftModelSelection?
        if case let .payload(resolved) = decision {
            payload = resolved
        } else {
            payload = nil
        }
        creating = true
        let lifetime = self.lifetime
        let submittedPrompt = prompt
        let recoveryBaseline = Set(model.createRecoveries(for: project.key).map(\.id))
        Task {
            let confirmation = await model.createSession(
                projectKey: project.key, prompt: submittedPrompt, model: payload)
            creating = false
            guard let confirmation else {
                // A 结果未知 or a definite failure keeps the sheet
                // open with the draft and the resend option. An accepted
                // create whose summary read failed instead leaves this exact
                // new recovery; if the sheet is already gone, release the
                // unhanded create owner immediately, otherwise remember its
                // exact id so a later close cannot leak that subscription.
                if let recovery = model.createRecoveries(for: project.key).first(where: {
                    !recoveryBaseline.contains($0.id)
                        && !$0.gone
                        && $0.prompt == submittedPrompt
                }) {
                    if lifetime.dismissed || lifetime.closed {
                        model.abandonCreatedSession(recovery.sessionId)
                    } else {
                        unhandedRecoveryIds.insert(recovery.id)
                    }
                }
                return
            }
            if lifetime.dismissed || lifetime.closed {
                // The sheet closed while the create was in flight —
                // cancel, system swipe, successful handoff or the whole
                // list leaving. The reply facts already settled in the
                // model; navigation never revives a closed surface and the
                // create owner releases unless the user re-entered the chat
                // some other way (§8.3).
                model.abandonCreatedSession(confirmation.sessionId)
                return
            }
            enterCreatedSession(confirmation)
        }
    }

    private func effortDefaultLabel(_ option: Wire.ModelOption) -> String {
        if let defaultEffort = option.defaultEffort {
            return "项目默认（\(defaultEffort)）"
        }
        return "项目默认"
    }

    /// Reselection clears a resolved error — the user addressed it.
    private func chooseModel(_ key: String?) {
        selection.selectModel(key)
        selectionProblem = nil
    }

    private func chooseEffort(_ pick: EffortPick) {
        selection.pickEffort(pick)
        selectionProblem = nil
    }

    private func modelPicker(_ config: Wire.RemoteProjectConfig) -> some View {
        Picker("模型", selection: Binding(
            get: { selection.modelKey },
            set: chooseModel
        )) {
            Text("项目默认").tag(String?.none)
            ForEach(config.models, id: \.optionKey) { option in
                Text("\(option.providerId)/\(option.modelId)")
                    .tag(Optional("\(option.providerId)/\(option.modelId)"))
            }
        }
        .accessibilityLabel("会话模型")
    }

    /// Effort rows for the EFFECTIVE model — the single
    /// CreateEffortPayload.effectiveModel implementation, same source
    /// the payload construction uses. Hidden when the model has no
    /// adjustable tiers.
    @ViewBuilder
    private func effortPicker(_ config: Wire.RemoteProjectConfig) -> some View {
        if let effective = CreateEffortPayload.effectiveModel(
            in: config, selectedModelKey: selection.modelKey),
           let efforts = effective.efforts,
           efforts.count > 1 {
            Picker("强度", selection: Binding(
                get: { selection.effortPick },
                set: chooseEffort
            )) {
                Text(effortDefaultLabel(effective))
                    .tag(EffortPick.projectDefault)
                if efforts.contains(nil) {
                    Text("不指定（由服务商决定）")
                        .tag(EffortPick.unspecified)
                }
                ForEach(efforts.compactMap { $0 }, id: \.self) { effort in
                    Text(effort).tag(EffortPick.specific(effort))
                }
            }
            .accessibilityLabel("会话强度")
        }
    }

    private func problemText(_ problem: EffortSelection.ValidationProblem) -> String {
        switch problem {
        case .modelNoLongerOffered:
            return "所选模型已不在项目配置中——请重新选择模型。"
        case .effortNotSupported:
            return "所选强度不被该模型支持——请重新选择强度。"
        case .effortHiddenButParked:
            return "该模型没有可调强度——请改用项目默认或不指定。"
        case .currentModelUnknown:
            return "项目默认模型暂时无法确认——请显式选择模型，或重置为项目默认。"
        case .configUnavailable:
            return "项目配置暂不可用，已选的模型或强度无法验证——请稍后重试或重置为项目默认。"
        }
    }

    /// One consolidated decision — validate + payload construction in
    /// the same production type the tests drive. The form never
    /// touches raw validate/resolve pairs.
    private func submission() -> EffortSelection.Submission {
        selection.submission(config: model.projectModels[project.key])
    }

    /// A confirmed create (fresh or resend) closes the sheet and
    /// navigates straight into the new session's chat (§7.1: 成功创建
    /// 直接进入新对话). The summary comes from the refreshed catalog
    /// keyed by the EXACT id the server returned — never a guess at
    /// "the latest".
    /// A confirmed create (fresh or resend) closes the sheet and
    /// navigates straight into the new session's chat (§7.1: 成功创建
    /// 直接进入新对话). The destination is exactly the confirmation
    /// THIS call returned (§8.3a: 按该次调用返回值携带摘要/身份) —
    /// never a global most-recent create and never a list lookup that
    /// another session's row could hijack.
    private func enterCreatedSession(_ confirmation: AppModel.CreateConfirmation) {
        guard !lifetime.dismissed, !lifetime.closed else {
            model.abandonCreatedSession(confirmation.sessionId)
            return
        }
        lifetime.closed = true
        createdSession = confirmation.summary
        dismiss()
    }
}

// MARK: chat

struct ChatView: View {
    @ObservedObject var model: AppModel
    let projectKey: String
    let session: Wire.SessionSummary
    /// VoiceOver focus restore targets: when the worker fullscreen
    /// closes, focus returns to the SURFACE IT WAS OPENED FROM — the
    /// transcript or the panel, never always the transcript.
    @AccessibilityFocusState private var transcriptFocused: Bool
    @AccessibilityFocusState private var panelFocused: Bool
    /// Where the current fullscreen was opened from.
    @State private var workerOpenedFromPanel = false
    @State private var draft = ""
    @State private var draftChanged = false
    @State private var viewLease: AppModel.ChatViewLease?
    @State private var showQuestions = false

    private var draftBinding: Binding<String> {
        Binding(
            get: { self.draft },
            set: { value in
                if value != self.draft, !self.draftChanged {
                    self.draftChanged = true
                }
                self.draft = value
            }
        )
    }
    @State private var activePanel: SessionPanel?
    /// The ONE open worker fullscreen overlay (delegation card or
    /// Workers row tap). Only the visible task's overlay is ever
    /// mounted, and inside it only the current page — reading state
    /// (tab, anchors, follow) lives in the model's per-task memory,
    /// not in hidden kept-alive view trees.
    @State private var visibleWorker: String?
    /// Test/preview support only; production callers omit it and startup
    /// remains the chat. It does not alter data or connection logic.
    var initialPanel: SessionPanel? = nil
    /// Test/preview support: opens one plan body / memory entry without
    /// user input. Production callers omit both.
    var initialPlan: String? = nil
    var initialMemoryRef: String? = nil
    /// The op awaiting resend confirmation. `explicit` = the user chose
    /// 重发 on the op itself; `sameText` = the compose text matches an
    /// unanswered send, so the normal button is rerouted here — the
    /// same request may not bypass the duplicate confirmation.
    @State private var confirmOp: PendingOp?
    @State private var confirmSameText = false
    /// The current-session model switch sheet (iphone-brand-and-
    /// model-1127): bound to THIS session's fixed identity.
    @State private var showModelPicker = false
    @Environment(\.colorScheme) private var scheme
    @Environment(\.scenePhase) private var scenePhase

    var engine: SyncEngine? { model.engines[session.id] }

    /// Desktop ModelPicker: the switch entry disables while a turn (or
    /// admin operation) runs, and everything hides until the grant is
    /// verified — the button appears exactly when a switch attempt is
    /// admissible in principle; final admission re-checks at submit.
    private var modelSwitchAdmissible: Bool {
        contentVisible
            && engine != nil
            && engine?.activeTurnId == nil
            && engine?.adminRunning == nil
            && model.phase == .connected
    }

    /// Grant verified on the CURRENT connection for this session's
    /// project. Until then NOTHING of the session renders: no cached
    /// transcript rows, no panel bodies, no question sheets, not even
    /// the session title (T4/C). Views stay in the hierarchy hidden so
    /// scroll positions and local state survive a quick reconnect, but
    /// they are invisible, untouchable and accessibility-hidden.
    private var contentVisible: Bool {
        model.rowsVisible(sessionId: session.id)
    }

    /// THE single visibility source of the transcript surface (§8.3
    /// 动作5): panels, the worker fullscreen, the question and model
    /// sheets, the resend-confirmation alert, grant verification, the
    /// system foreground/background phase and leaving all fold into
    /// this one input. The transcript reports it to the model
    /// synchronously; queued older demands carry the visibility epoch
    /// of their decision instant.
    private var transcriptExposed: Bool {
        contentVisible
            && activePanel == nil
            && visibleWorker == nil
            && !showQuestions
            && !showModelPicker
            && confirmOp == nil
            && scenePhase == .active
    }

    /// The panel surface's exposure, the same accounting as the
    /// transcript's minus `activePanel` itself (the panel only renders
    /// while one is active): the worker fullscreen, the question and
    /// model sheets, the resend-confirmation alert and the system
    /// foreground phase all cover the mounted panel without unmounting
    /// it — the panel keeps its list and scroll position but must not
    /// read while covered.
    private var panelExposed: Bool {
        contentVisible
            && visibleWorker == nil
            && !showQuestions
            && !showModelPicker
            && confirmOp == nil
            && scenePhase == .active
    }

    var body: some View {
        ZStack {
            sessionBody
            if let taskId = visibleWorker {
                // The fullscreen covers the ENTIRE session view —
                // panel strip, transcript/panel, composer and the
                // keyboard: nothing underneath accepts touches or
                // VoiceOver focus while it is up, and closing restores
                // exactly what was there because nothing below ever
                // unmounted. The toolbar hides below in parallel.
                WorkerFullscreenOverlay(
                    sessionId: session.id, taskId: taskId, model: model,
                    // 问题表/模型选择/重发确认等 sheet 与 alert 盖住
                    // 全屏期间, 活动页不曝光 —— 回看不发新请求、回包
                    // 不落地 (复审 P2 遮挡门控)。
                    covered: showModelPicker || showQuestions || confirmOp != nil
                ) {
                    model.workerFullscreenClosed(sessionId: session.id, taskId: taskId)
                    withAnimation(.easeInOut(duration: 0.2)) { visibleWorker = nil }
                    // 开关焦点: closing returns VoiceOver focus to the
                    // surface the overlay was opened FROM — the panel
                    // when it covered a panel, the transcript otherwise.
                    if workerOpenedFromPanel, activePanel != nil {
                        panelFocused = true
                    } else {
                        transcriptFocused = true
                    }
                }
                .zIndex(2)
            }
        }
    }

    private var sessionBody: some View {
        VStack(spacing: 0) {
            // One tap into a panel and one tap back. Switching this state
            // does not detach, stop, cancel, clear the draft, or destroy
            // the transcript scroll view; the transcript stays in the
            // hierarchy under the panel overlay.
            SessionPanelStrip(active: $activePanel)
                .opacity(contentVisible ? 1 : 0)
                .allowsHitTesting(contentVisible && visibleWorker == nil)
                .accessibilityHidden(!contentVisible || visibleWorker != nil)
            ZStack {
                chatContent
                    .opacity(activePanel == nil && contentVisible ? 1 : 0)
                    .allowsHitTesting(activePanel == nil && contentVisible && visibleWorker == nil)
                    .accessibilityHidden(activePanel != nil || !contentVisible || visibleWorker != nil)
                    .accessibilityFocused($transcriptFocused)
                if !contentVisible {
                    // Verification shell: a connecting note only — never
                    // the previous connection's rows/panels/questions.
                    VStack(spacing: 8) {
                        ProgressView()
                        Text("正在核验授权并接入…")
                            .font(.system(size: DSTheme.Font.sm))
                            .foregroundStyle(DSTheme.ink3(scheme))
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .background(DSTheme.bg(scheme))
                    .accessibilityLabel("正在核验授权")
                }
                if let activePanel, contentVisible {
                    SessionPanelView(model: model, sessionId: session.id, panel: activePanel,
                                     initialPlan: initialPlan, initialMemoryRef: initialMemoryRef,
                                     panelExposed: panelExposed,
                                     openWorkerFullscreen: { taskId, status in openWorkerFullscreen(taskId, statusHint: status) })
                        .background(DSTheme.bg(scheme))
                        .transition(.opacity)
                        // The fullscreen overlay covers the panel like
                        // it covers the transcript: no touches, no
                        // accessibility content underneath.
                        .allowsHitTesting(visibleWorker == nil)
                        .accessibilityHidden(visibleWorker != nil)
                        .accessibilityFocused($panelFocused)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .background(DSTheme.bg(scheme))
        .navigationTitle(contentVisible
            ? model.sessionDisplayTitle(sessionId: session.id, fallback: session.title, abbreviated: true)
            : "")
        .navigationBarBackButtonHidden(visibleWorker != nil)
        .onDisappear {
            // ChatView 离开释放打开标记: a trailing read must never
            // chase a task nobody is looking at — reopening refetches
            // through the revision machine.
            if let taskId = visibleWorker {
                model.workerFullscreenClosed(sessionId: session.id, taskId: taskId)
                visibleWorker = nil
            }
        }
        .onChange(of: model.projectOf[session.id] == nil) { _, gone in
            // 最终撤权: the project ownership fact is gone — revoked
            // or wiped — which is final, unlike a connection drop that
            // keeps the routing cache. The open intent dies with it:
            // nothing cached may re-render if a same-shaped project
            // ever reappears, and the overlay closes rather than
            // showing an empty shell.
            if gone, let taskId = visibleWorker {
                model.workerFullscreenClosed(sessionId: session.id, taskId: taskId)
                visibleWorker = nil
            }
        }
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                if contentVisible, visibleWorker == nil,
                   let count = engine?.pendingQuestions.count, count > 0 {
                    Button {
                        showQuestions = true
                    } label: {
                        Label("\(count)", systemImage: "questionmark.circle")
                    }
                    .frame(minWidth: 44, minHeight: 44)
                    .accessibilityLabel("待回答问题数：\(count)")
                }
            }
        }
        .sheet(isPresented: $showModelPicker) {
            ModelPickerSheet(model: model, sessionId: session.id)
        }
        .sheet(isPresented: $showQuestions) {
            WorkerQuestionsSheet(
                model: model,
                sessionId: session.id,
                questions: engine?.questionOrder.compactMap { key in
                    engine?.pendingQuestions[key].map { question in (key, question) }
                } ?? []
            )
        }
        .alert("确认重发？", isPresented: Binding(
            get: { confirmOp != nil },
            set: { if !$0 { confirmOp = nil; confirmSameText = false } }
        )) {
            Button("重发", role: .destructive) {
                if let op = confirmOp {
                    Task { await model.resend(op: op, sessionId: session.id) }
                }
                confirmOp = nil
                confirmSameText = false
            }
            Button("取消", role: .cancel) { confirmOp = nil; confirmSameText = false }
        } message: {
            Text(confirmOp.map { op in
                switch op.kind {
                case .turnStart:
                    return confirmSameText
                        ? "这条消息的上次发送未收到响应；若已受理，重发会产生第二条相同消息。"
                        : "上次发送未收到响应；若已受理，重发会产生第二条相同消息。"
                case .turnStop: return "停止请求未收到响应；重发可能作用于已变化的回合。"
                case .workerAnswer: return "回答未收到响应；重发可能与 worker 的记录冲突。"
                case .sessionCreate: return "创建未收到响应；重发会新建第二个会话。"
                }
            } ?? "")
        }
        .onAppear {
            // Claim the lease synchronously at the genuine appearance.
            // Asynchronous continuations only capture this immutable value
            // and never claim a new lease themselves, so a cancelled or
            // late async start can never adopt a newer lease.
            let lease: AppModel.ChatViewLease
            if let existing = viewLease,
               model.isCurrentChatViewLease(sessionId: session.id, lease: existing) {
                lease = existing
            } else {
                lease = model.beginChatViewLease(sessionId: session.id)
                viewLease = lease
            }
            if activePanel == nil { activePanel = initialPanel }
            if let saved = model.draft(for: session.id), draft.isEmpty, !draftChanged {
                draft = saved.text
            }
            Task {
                await model.view(session: session, projectKey: projectKey, lease: lease)
                guard model.isCurrentChatViewLease(sessionId: session.id, lease: lease) else { return }
                if let saved = model.draft(for: session.id), draft.isEmpty, !draftChanged {
                    draft = saved.text
                }
            }
        }
        .onChange(of: draft) { _, value in
            // Scoped save: a stale lease's edits can never clobber the
            // current appearance's draft.
            guard let lease = viewLease else { return }
            model.saveDraft(sessionId: session.id, text: value, lease: lease)
        }
        .onChange(of: activePanel) { _, value in
            if value != nil {
                #if canImport(UIKit)
                UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
                #endif
            }
        }
        .onDisappear {
            // Persist the in-progress draft, then detach THIS session's
            // subscription only (§7.1/§8.2): never a stop, never a
            // close — the daemon keeps the turn and workers running.
            // A stale disappearance neither saves nor ends the lease, so
            // it cannot clobber the current appearance's draft.
            let finalDraft: String
            if draft.isEmpty, !draftChanged, let saved = model.draft(for: session.id) {
                finalDraft = saved.text
            } else {
                finalDraft = draft
            }
            guard let lease = viewLease,
                  model.saveDraftAndEndChatViewLease(sessionId: session.id, text: finalDraft, lease: lease) else { return }
            Task { await model.leave(sessionId: session.id, lease: lease) }
        }
    }

    private var chatContent: some View {
        VStack(spacing: 0) {
            ChatTranscriptScroll(
                rows: RowsReducer.displayRows(model.rows(for: session.id),
                                              historyTruncated: model.historyHasMore[session.id] == true,
                                              elapsedByCall: model.engines[session.id]?.elapsedByCall,
                                              activeTurnRunning: model.engines[session.id]?.running ?? false,
                                              activeTurnBeforeMessageId: model.engines[session.id]?.activeTurnBeforeMessageId),
                engine: engine,
                hasMoreHistory: model.historyHasMore[session.id] == true,
                openWorker: { taskId, status in
                    openWorkerFullscreen(taskId, statusHint: status)
                },
                model: model,
                sessionId: session.id,
                visible: transcriptExposed
            )
            if let ops = model.unknownBySession[session.id], !ops.isEmpty {
                UnknownOpsBanner(
                    ops: ops,
                    hints: model.pendingHints,
                    inFlight: model.inFlight,
                    onResend: { op in confirmOp = op },
                    onDiscard: { op in
                        model.discardPending(op: op, sessionId: session.id)
                    }
                )
            }
            // A still-subscribed chat whose project list was hidden can
            // fail its targeted summary refresh while this transcript is
            // away. Keep the transcript intact and offer a retry scoped
            // to exactly this session id; notifications never loop it.
            if let hiddenError = model.hiddenSessionErrors[session.id] {
                HStack(spacing: 8) {
                    Text(hiddenError)
                        .font(.system(size: DSTheme.Font.xs))
                        .foregroundStyle(DSTheme.error(scheme))
                        .lineLimit(2)
                    Spacer()
                    Button("重试") {
                        Task { await model.retryHiddenSessionSummary(sessionId: session.id) }
                    }
                    .font(.system(size: DSTheme.Font.xs))
                    .frame(minHeight: 32)
                }
                .padding(.horizontal)
                .padding(.bottom, 4)
            }
            // The determinate subscription failure of THIS session
            // (driver terminal): never a forever 正在接入 — shows the
            // cause with a manual retry, and "他处持有"/"未打开" states
            // with their own action (§2.4/T3). It never bleeds into
            // other sessions' views.
            if let sessionError = model.sessionErrors[session.id] {
                HStack(spacing: 8) {
                    Text(sessionError.text)
                        .font(.system(size: DSTheme.Font.xs))
                        .foregroundStyle(DSTheme.error(scheme))
                        .lineLimit(2)
                    Spacer()
                    if sessionError.kind == .notHostedOnMac {
                        Button("打开") {
                            model.sessionErrors.removeValue(forKey: session.id)
                            Task { await model.openSession(projectKey: projectKey, sessionId: session.id) }
                        }
                        .font(.system(size: DSTheme.Font.xs))
                        .frame(minHeight: 32)
                    } else if sessionError.kind != .ownedByOtherProcess {
                        Button("重试") {
                            if sessionError.kind == .historyReadFailed {
                                // History reads re-arm their own demand
                                // (the exact end that failed) — the
                                // subscription driver is unrelated and
                                // must not re-attach for a paging error.
                                Task { await model.retryHistoryRead(sessionId: session.id) }
                            } else {
                                model.sessionErrors.removeValue(forKey: session.id)
                                Task { await model.retrySession(sessionId: session.id) }
                            }
                        }
                        .font(.system(size: DSTheme.Font.xs))
                        .frame(minHeight: 32)
                    }
                    Button(role: .cancel) {
                        model.sessionErrors.removeValue(forKey: session.id)
                    } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 10))
                    }
                    .accessibilityLabel("关闭错误提示")
                }
                .padding(.horizontal)
                .padding(.bottom, 4)
            }
            // This session's own command errors — scoped, dismissible,
            // never bleeding into other sessions (§5.4).
            if let opError = model.opErrors[session.id] {
                HStack(spacing: 8) {
                    Text(opError)
                        .font(.system(size: DSTheme.Font.xs))
                        .foregroundStyle(DSTheme.error(scheme))
                        .lineLimit(2)
                    Spacer()
                    Button(role: .cancel) {
                        model.opErrors.removeValue(forKey: session.id)
                    } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 10))
                    }
                    .accessibilityLabel("关闭错误提示")
                }
                .padding(.horizontal)
                .padding(.bottom, 4)
            }
            if let error = model.lastError {
                Text(error)
                    .font(.system(size: DSTheme.Font.xs))
                    .foregroundStyle(DSTheme.error(scheme))
                    .padding(.horizontal)
                    .padding(.bottom, 4)
            }
            ChatComposer(
                draft: draftBinding,
                canSend: !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                running: engine?.activeTurnId != nil,
                stopRequested: engine?.stopRequested == true,
                modelLabel: composerModelLabel,
                onModelTap: modelSwitchAdmissible ? { showModelPicker = true } : nil,
                placeholder: composerPlaceholder,
                onSend: sendDraft,
                onStop: { Task { await model.stop(sessionId: session.id) } }
            )
        }
    }

    /// Desktop Composer.tsx:216-222 — the label is the CURRENT
    /// session model: snapshot `model` updated by `model/changed`
    /// (engine), falling back to the session summary's own `model`
    /// string only while the engine hasn't attached. The project
    /// config's first/default model is NEVER a valid answer: a session
    /// created with a different pick would be mislabeled.
    private var composerModelLabel: String? {
        if let identity = engine?.model {
            let effort = identity.effort.map { " · \($0)" } ?? ""
            return "\(identity.modelId)\(effort)"
        }
        return session.model.isEmpty ? nil : session.model
    }

    /// Desktop Composer.tsx:143-161 — the placeholder states the real
    /// state of the kernel and the turn; sending/stopping semantics
    /// (buttons, disabling) are unchanged.
    private var composerPlaceholder: String {
        guard model.phase == .connected else { return "内核没有运行" }
        guard contentVisible else { return "正在核验授权…" }
        if model.sessionErrors[session.id] != nil {
            return "会话接入失败；可重试"
        }
        guard engine != nil else { return "正在接入这个会话…" }
        if engine?.activeTurnId != nil {
            return engine?.stopRequested == true
                ? "正在停止回合"
                : "回合进行中；可以停止"
        }
        return "发消息给内核…"
    }

    /// Delegation card / Workers row tap: open (or re-open) the
    /// task's fullscreen overlay directly above the current surface —
    /// the source (transcript or panel) stays mounted beneath it, so
    /// returning lands exactly where the user left (§5 形态). The
    /// caller passes the status of the row it rendered: the initial
    /// pick uses evidence the user actually saw, never a hidden guess.
    private func openWorkerFullscreen(_ taskId: String, statusHint: String? = nil) {
        // Remember the source surface: closing returns focus there.
        workerOpenedFromPanel = activePanel != nil
        if visibleWorker != taskId {
            withAnimation(.easeInOut(duration: 0.2)) { visibleWorker = taskId }
        }
        model.workerFullscreenOpened(sessionId: session.id, taskId: taskId,
                                     statusHint: statusHint)
    }

    private func sendDraft() {
        let text = draft
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        // The SAME text already has an unanswered send: the normal
        // button may not bypass the duplicate confirmation — reroute to
        // the op's explicit resend. Different text is a different
        // message and sends directly.
        if let pending = model.unknownBySession[session.id]?.first(where: {
            $0.kind == .turnStart && $0.text == text
        }) {
            // In flight: the original request may still answer —
            // sending again now would be a definite duplicate, no
            // user decision can fix that, so the tap simply does
            // nothing. Unknown: the duplicate decision belongs to
            // the user — route through the explicit confirmation.
            guard !model.inFlight.contains(pending.id) else { return }
            confirmOp = pending
            confirmSameText = true
            return
        }
        Task {
            await model.send(sessionId: session.id, text: text)
            // The compose box clears only when the server confirmed the
            // send and no newer draft/pending remains — a disconnect
            // keeps both the text and the 结果未知 record (§7.1).
            if model.unknownBySession[session.id]?.isEmpty != false,
               (model.draft(for: session.id)?.text.isEmpty ?? true) {
                draft = ""
            }
        }
    }
}

/// One or more unanswered ops on a session: each offers the stored
/// original operation (resend — the SAME command, not a new generic
/// send) or discard, both explicit user actions (§8.3).
struct UnknownOpsBanner: View {
    let ops: [PendingOp]
    /// Facts the server proves about each op (target ended, question
    /// gone) — appended under the 结果未知 label; never a "sent" claim.
    var hints: [String: String] = [:]
    /// Ops whose request is in flight on the current connection —
    /// they are 发送中, not yet 结果未知, and must not be resent.
    var inFlight: Set<String> = []
    let onResend: (PendingOp) -> Void
    let onDiscard: (PendingOp) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(ops) { op in
                if inFlight.contains(op.id) {
                    // In flight: the request may still be answered —
                    // neither resending nor discarding is honest yet
                    // (discarding would lose the op's identity and
                    // invite an immediate duplicate submission).
                    HStack {
                        Label("发送中…", systemImage: "paperplane")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Spacer()
                    }
                } else {
                    HStack {
                        Label(Self.label(op, hint: hints[op.id]),
                              systemImage: "exclamationmark.triangle")
                            .font(.caption)
                            .foregroundStyle(.orange)
                            .lineLimit(2)
                        Spacer()
                        Button("重发…") { onResend(op) }
                            .font(.caption)
                            .frame(minWidth: 44, minHeight: 44)
                        Button("放弃") { onDiscard(op) }
                            .font(.caption)
                            .frame(minWidth: 44, minHeight: 44)
                    }
                }
            }
        }
        .padding(.horizontal)
    }

    static func label(_ op: PendingOp, hint: String? = nil) -> String {
        let base = switch op.kind {
        case .turnStart: "发送结果未知（可能已送达）"
        case .turnStop: "停止请求结果未知"
        case .workerAnswer: "回答结果未知"
        case .sessionCreate: "创建结果未知（重发会新建第二个会话）"
        }
        return hint.map { "\(base)·\($0)" } ?? base
    }
}

// MARK: worker questions

/// Question shapes follow the wire `WorkerQuestion`: a
/// `session/request_permission` carries `details["options"]`
/// (`{optionId,name}`) → `.selected{optionId}`; `_pi/input`-style asks
/// for free text → `.text{value}`; everything can be `.cancelled`. Key =
/// taskId+generation+requestId via the stored WorkerAddress.
struct WorkerQuestionsSheet: View {
    @ObservedObject var model: AppModel
    let sessionId: String
    /// (composite key, question) pairs — requestId alone is not unique
    /// across workers/generations.
    let questions: [(key: Wire.QuestionKey, question: Wire.WorkerQuestion)]
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            List(questions, id: \.key) { entry in
                QuestionCard(model: model, sessionId: sessionId,
                           key: entry.key, question: entry.question)
            }
            .navigationTitle("Worker 提问")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("关闭") { dismiss() }
                }
            }
        }
        .presentationDetents([.medium, .large])
    }
}

/// Question shapes mirror the desktop QuestionCard:
/// - `session/request_permission`: toolCall title/kind/rawInput +
///   `details["options"]` {optionId,name,kind?} → .selected{optionId}
/// - `_pi/input`: free text (prefill/placeholder) → .text{value}
/// - `_ga/input`: options + free text → .selected / .text
/// - anything else: details + 忽略 → .cancelled
/// Identity is (taskId, generation, requestId) via QuestionKey.
struct QuestionCard: View {
    @ObservedObject var model: AppModel
    let sessionId: String
    let key: Wire.QuestionKey
    let question: Wire.WorkerQuestion
    @State private var freeText = ""

    /// `details["options"]` entries `[{optionId,name,kind?}]` — present
    /// for permission and `_ga/input`-style questions.
    private var options: [(id: String, name: String, kind: String?)] {
        guard let raw = question.details?["options"]?.array else { return [] }
        return raw.compactMap { item in
            guard let id = item["optionId"]?.string else { return nil }
            return (id,
                    item["name"]?.string ?? item["title"]?.string ?? id,
                    item["kind"]?.string)
        }
    }

    private func field(_ name: String, _ nested: String...) -> JSONValue? {
        var value = question.details?[name]
        for key in nested { value = value?[key] }
        return value
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text(sourceLabel).font(.caption).foregroundStyle(.orange)
                Text(key.taskId).font(.caption2.monospaced()).foregroundStyle(.secondary)
            }
            switch question.method {
            case "session/request_permission":
                permissionBody
            case "_pi/input":
                piInputBody
            case "_ga/input":
                gaInputBody
            default:
                otherBody
            }
        }
        .padding(.vertical, 4)
    }

    private var sourceLabel: String {
        switch question.method {
        case "session/request_permission": return "请求权限"
        case "_pi/input": return "Pi 需要输入"
        case "_ga/input": return "GenericAgent 需要输入"
        default: return question.method
        }
    }

    private var permissionBody: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(field("toolCall", "title")?.string ?? question.title)
                .font(.headline)
            if let kind = field("toolCall", "kind")?.string {
                Text("种类：\(kind)").font(.caption).foregroundStyle(.secondary)
            }
            if let raw = field("toolCall", "rawInput") {
                Text((try? raw.serialized()) ?? "")
                    .font(.caption2.monospaced())
                    .lineLimit(6)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                    .background(.secondary.opacity(0.08))
                    .clipShape(RoundedRectangle(cornerRadius: 6))
            }
            optionsRow
            if options.contains(where: { $0.kind == "allow_always" }) {
                Text("“总是允许”由后端定义作用范围，可能覆盖之后同类操作。")
                    .font(.caption2).foregroundStyle(.secondary)
            }
        }
    }

    private var piInputBody: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(question.title).font(.headline)
            TextField(field("placeholder")?.string ?? "输入回答", text: $freeText)
                .textFieldStyle(.roundedBorder)
                .accessibilityLabel("回答内容")
            HStack {
                Button("提交") { answer(.text(value: freeText)) }
                    .frame(minHeight: 44)
                    .disabled(freeText.isEmpty)
                Button("取消") { answer(.cancelled) }
                    .frame(minHeight: 44)
                    .foregroundStyle(.red)
            }
        }
    }

    private var gaInputBody: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(field("question")?.string ?? question.title)
                .font(.headline)
            optionsRow
            HStack {
                TextField("或者直接写回答", text: $freeText)
                    .textFieldStyle(.roundedBorder)
                Button("提交") { answer(.text(value: freeText)) }
                    .frame(minHeight: 44)
                    .disabled(freeText.isEmpty)
                Button("忽略") { answer(.cancelled) }
                    .frame(minHeight: 44)
                    .foregroundStyle(.red)
            }
        }
    }

    private var otherBody: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(question.title).font(.headline)
            if let details = question.details,
               let text = try? details.serialized() {
                Text(text)
                    .font(.caption2.monospaced())
                    .lineLimit(6)
            }
            Button("忽略") { answer(.cancelled) }
                .frame(minHeight: 44)
        }
    }

    private var optionsRow: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(options, id: \.id) { option in
                Button(option.name) { answer(.selected(optionId: option.id)) }
                    .frame(minHeight: 44)
                    .accessibilityHint("选择 \(option.name)")
            }
            if !options.isEmpty {
                Button("忽略") { answer(.cancelled) }
                    .frame(minHeight: 44)
                    .foregroundStyle(.red)
            }
        }
    }

    private func answer(_ answer: Wire.WorkerAnswer) {
        Task {
            await model.answerWorker(sessionId: sessionId, key: key, answer: answer)
        }
    }
}

// MARK: settings

struct SettingsView: View {
    @ObservedObject var model: AppModel

    var body: some View {
        Form {
            Section("连接") {
                LabeledContent("状态") {
                    switch model.phase {
                    case .connected: Text("已连接").foregroundStyle(.green)
                    case .restoring: Text("正在连接…")
                    case .unpaired: Text("未配对")
                    case .pairingWaitingApproval: Text("等待桌面批准")
                    case let .unreachable(reason): Text(reason).foregroundStyle(.red)
                    }
                }
                LabeledContent("服务器", value: model.serverHost)
                LabeledContent("设备名", value: model.deviceName)
            }
            Section("授权项目（只读）") {
                ForEach(model.grantedProjects, id: \.key) { project in
                    Text(project.displayName)
                }
            }
            NotificationSection(model: model)
            if let error = model.lastError {
                Section { Text(error).foregroundStyle(.red) }
            }
            Section {
                Button("解除配对", role: .destructive) {
                    Task { await model.unpair() }
                }
                .frame(minHeight: 44)
                .accessibilityHint("清除本机令牌与该服务器的所有草稿")
            }
        }
        .navigationTitle("连接与设备")
    }
}

/// Terminal-state notifications (plan stop-notifications). Everything
/// shown is verbatim server/system truth: `notify/status` for the
/// daemon's APNs capability and this device's registration, the local
/// permission as iOS reports it. The permission request is ONLY the
/// explicit button — never automatic. With no APNs configured the app
/// still alerts while it is alive (local notifications); the row says
/// exactly that instead of promising background delivery.
struct NotificationSection: View {
    @ObservedObject var model: AppModel

    private var apnsText: String {
        guard model.isPushBuild else {
            return "此安装为普通版（无推送签名能力）— 仅 App 打开期间有提醒；推送需使用 Push 构建"
        }
        guard let status = model.notifyStatus else { return "未知（未连接或未读）" }
        switch status.apns {
        case .ready:
            return "已配置（后台/锁屏可收到推送）"
        case .incomplete(let missing):
            return "后台推送配置不完整（缺 \(missing.joined(separator: ", "))）— 仅 App 打开期间有提醒"
        case .error(let detail):
            return "后台推送配置无效（\(detail)）— 仅 App 打开期间有提醒；修好密钥后按原启动方式重启 Mac 服务（桌面受管安装：设置 → 后台服务 → 正常重启）"
        case .unconfigured:
            return "后台未配置推送 — 仅在 App 打开期间有提醒（前台提醒经实时连接，App 挂起后收不到）"
        }
    }

    private var permissionText: String {
        switch model.notificationPermission {
        case "authorized": return "系统已允许"
        case "provisional": return "系统已允许（临时）"
        case "ephemeral": return "系统已允许（临时会话）"
        case "denied": return "系统已拒绝 — 请在 设置 → 通知 中允许 ruagent"
        case "notDetermined": return "尚未向系统申请"
        default: return "未知"
        }
    }

    /// The APNs REGISTRATION failure is a fact of its own — never
    /// folded into the system permission text (errata round 5).
    private var registrationErrorText: String? {
        model.pushRegistrationError.map { "推送注册失败（\($0)）— 普通版无推送能力属预期；Push 版请检查签名" }
    }

    /// Facts, not a bool: build capability, server-side registration,
    /// and the user switch as SEPARATE rows of truth (errata round 5:
    /// 区分实际配置的事实).
    private var registrationText: String {
        guard model.isPushBuild else { return "普通版：无推送能力（已向服务器声明）" }
        guard let status = model.notifyStatus else { return "未知（未连接）" }
        if status.pushRegistered == true {
            return status.pushEnabled == false
                ? "已在服务器注册 — 用户开关：关（两处均静默）"
                : "已在服务器注册 — 用户开关：开"
        }
        return "未在服务器注册 — 锁屏/后台收不到"
    }

    var body: some View {
        Section("通知（会话停止）") {
            LabeledContent("后台推送（APNs）") {
                Text(apnsText).font(.footnote)
            }
            LabeledContent("系统权限") {
                Text(permissionText).font(.footnote)
            }
            if let registrationErrorText {
                LabeledContent("推送注册") {
                    Text(registrationErrorText).font(.footnote)
                }
            }
            LabeledContent("本机注册状态") {
                Text(registrationText).font(.footnote)
            }
            #if os(iOS)
            if model.notificationPermission == "notDetermined" {
                Button("开启通知") {
                    // The ONE explicit permission request — everything
                    // after the answer flows through the model's single
                    // registration driver like any other trigger.
                    Task { await model.userRequestsNotificationPermission() }
                }
                .frame(minHeight: 44)
                .accessibilityHint("向系统申请通知权限")
            }
            #endif
            if model.notifyStatus?.pushRegistered == true {
                Toggle("接收推送", isOn: Binding(
                    get: { model.notifyStatus?.pushEnabled ?? true },
                    set: { value in Task { await model.setPushEnabled(value) } }
                ))
                .accessibilityHint("服务器侧保存的本设备推送开关")
            }
        }
    }
}

/// Pure, headless-testable scroll-follow state machine (errata §2/D):
/// new content follows ONLY while the user is pinned at the bottom.
/// The bottom sentinel disappearing right after a content change that
/// the view itself ordered is a LAYOUT artifact, not a user gesture —
/// exactly one such disappearance is absorbed per growth event; any
/// disappearance while no growth is pending means the user scrolled
/// away and unpins. Panel switches must not scroll at all: `active`
/// false suppresses every follow, and re-activation never force-scrolls.
/// The pinned/follow truth of ONE reading surface. The struct is a
/// shell over a shared cell: every copy mutates ONE underlying truth,
/// because the surface's event chain lives on the scroll box (so the
/// box's callbacks never capture the whole view value — §8.3 r4) and
/// both the view and the box hold their own struct copies of what
/// must logically be a single policy.
public struct ScrollPolicy: Sendable {
    private final class Cell: @unchecked Sendable {
        var pinned = true
        var pendingGrowth = 0
    }
    private let cell = Cell()

    public var pinned: Bool { cell.pinned }
    /// Growth events the view is about to scroll for: each absorbs at
    /// most one sentinel disappearance.

    public init() {}

    public enum Action: Equatable, Sendable {
        case followBottom
        case none
    }

    /// Content changed (row count or in-place text growth): follow only
    /// when pinned AND the transcript is the visible surface.
    @discardableResult
    public func contentChanged(active: Bool) -> Action {
        guard active, cell.pinned else { return .none }
        cell.pendingGrowth += 1
        return .followBottom
    }

    /// The bottom sentinel disappeared from the viewport.
    public func sentinelDisappeared() {
        if cell.pendingGrowth > 0 {
            // Layout settling after a self-ordered scroll — not the
            // user's gesture; stay pinned.
            cell.pendingGrowth -= 1
            return
        }
        cell.pinned = false
    }

    /// The bottom sentinel (re)appeared: the user is at the bottom.
    public func sentinelAppeared() {
        cell.pinned = true
    }

    /// A downward content drag — the user pulling older rows INTO the
    /// viewport — is unambiguous reading intent: it unpins immediately,
    /// even when growth absorptions are still pending. The sentinel
    /// bookkeeping alone cannot tell "scrolled away because content
    /// grew" from "scrolled away because the user pulled", so growth
    /// otherwise SWALLOWED the first upward reads (pendingGrowth 吞上翻).
    /// VoiceOver/momentum scrolling still uses the sentinel path.
    public func userDraggedTowardOlder() {
        cell.pinned = false
        cell.pendingGrowth = 0
    }
}


/// Tool-group expansion memory (§8.3: 跨页改键时展开状态保留). A
/// cross-page prepend can rebuild a group around an earlier member,
/// changing its key (`g:<firstMember>`) — a state keyed by the group
/// key would reset to collapsed even though the user was reading the
/// expanded members. The memory keys expansion state by the group's
/// member set and resolves a re-keyed group by maximal member overlap.
public final class GroupExpansionMemory {
    /// Members of a group are consecutive read-only tools — group
    /// member sets are always disjoint, so the sorted join is a stable
    /// identity while the group is unchanged.
    public init() {}
    private var exact: [String: Bool] = [:]

    private static func identity(of members: [String]) -> String {
        members.sorted().joined(separator: "|")
    }

    public func isOpen(members: [String], defaultOpen: Bool) -> Bool {
        let id = Self.identity(of: members)
        if let value = exact[id] { return value }
        // The group was rebuilt (prepended or extended members): find
        // the remembered set overlapping most — the same group after
        // a re-key carries its expansion state along.
        let current = Set(members)
        var best: (overlap: Int, open: Bool)?
        for (key, open) in exact {
            let overlap = key.split(separator: "|").map(String.init)
                .filter { current.contains($0) }.count
            if overlap > 0, overlap > (best?.overlap ?? 0) {
                best = (overlap, open)
            }
        }
        return best?.open ?? defaultOpen
    }

    /// The effective-state write-back (init resolution, rebuild
    /// carry-over): bookkeeping only — it is not a user toggle, so it
    /// must never arm the layout-noise window (§8.3 r4/r5: 初始化
    /// 的写回不与真实 toggle 一起打布局标记).
    public func rememberOpen(_ open: Bool, members: [String]) {
        exact[Self.identity(of: members)] = open
    }

    /// An explicit user toggle: remembered AND signalled — the toggle
    /// rewrites geometry without any rows-model mutation, so the
    /// transcript surface arms exactly one layout-noise window.
    public func setOpen(_ open: Bool, members: [String]) {
        rememberOpen(open, members: members)
        onToggled?()
    }

    /// An explicit user toggle (never the rebuild-time lookups): the
    /// transcript surface hooks this to arm its layout-noise window,
    /// because the toggle is not a rows-model mutation yet it rewrites
    /// geometry just the same (§8.3 r4: 展开变化布局不应触发加载).
    public var onToggled: (() -> Void)?

    /// The transcript surface's measurement-probe factory: expanded
    /// members render one probe each under their own stable key, so
    /// the anchor capture can refine a group binding into the exact
    /// member being read and correct against its live position
    /// (§8.3b). nil outside a measured transcript.
    public var measureMembers: ((String) -> AnyView?)?
}

/// Non-rendering scroll state of one transcript: the captured platform
/// scroll view, the prefetch machine, the intent-chain bookkeeping and
/// the anchor state. Held in `@State` as a reference so preference and
/// observer callbacks never re-render the view for measurement writes.
/// The transcript scroll surface: rows, inline question cards, the live
/// status line — with desktop scroll semantics (errata §2): new content
/// follows only while the user is pinned near the bottom; scrolling up
/// to read older rows or switching panels never yanks the position.
///
/// iphone-loading-design §4 / §8.3: the scroll bridge's production
/// semantics live in `ChatScrollController` — input, measurement and
/// execution separated, shared across platforms. This view wires the
/// SwiftUI-side events (mutations, frame deliveries, visibility,
/// VoiceOver focus, the scroll-position binding) into the controller
/// and attaches the platform adapter the probe finds.
struct ChatTranscriptScroll: View {
    let rows: [RowsReducer.DisplayRow]
    let engine: SyncEngine?
    let hasMoreHistory: Bool
    let openWorker: (String, String?) -> Void
    @ObservedObject var model: AppModel
    let sessionId: String
    /// Whether the transcript is the actually-visible surface — the ONE
    /// visibility input: chat tab in front, no panel, no worker
    /// fullscreen, no sheet or alert covering it, grant verified, app
    /// foregrounded. The parent computes all of it; this view reports
    /// it synchronously and reacts to nothing else.
    var visible: Bool = true
    /// VoiceOver focus moved onto a row: browsing intent (§4).
    @AccessibilityFocusState private var focusedRowKey: String?
    @Environment(\.colorScheme) private var scheme
    /// The follow state machine — pure inputs in, scroll decisions out.
    @State private var policy = ScrollPolicy()
    @State private var defaultController = ChatScrollController()
    #if canImport(UIKit)
    @State private var io = UIKitTranscriptIO()
    #elseif canImport(AppKit)
    @State private var io = MacTranscriptIO()
    #endif
    /// §4 保位 first-choice mechanism: the platform anchors the
    /// topmost visible row BY KEY and preserves its position across
    /// prepends natively.
    @State private var scrollPosition: String?

    private var controller: ChatScrollController { defaultController }

    var body: some View {
        // Live inputs re-bind at every evaluation — the controller
        // always reads the CURRENT generation's facts.
        controller.liveVisible = visible
        controller.liveRowCount = rows.count
        controller.currentRows = rows
        // The ONE observed fact: reading it here makes the body depend
        // on exactly this identity (and nothing else — the controller's
        // other state is never read inside view evaluation), so capture,
        // replacement and handback re-render precisely the rows whose
        // reporter membership changed. A plain copy is passed down so
        // lazily built rows never observe per-frame controller state.
        let retainedAnchorKey = controller.retainedAnchor.key
        if controller.firstRowKey == nil, let first = rows.first?.key {
            controller.firstRowKey = first
        }
        controller.model = model
        controller.sessionId = sessionId
        controller.policy = policy
        controller.expansionMemory.onToggled = { [weak controller] in
            // An explicit expansion toggle rewrites geometry without a
            // rows mutation: movement across it without a measurable
            // same-visible reference is noise, never input.
            controller?.layoutGeometryChanged()
        }
        controller.expansionMemory.measureMembers = { key in
            // Expanded members measure their own frames keyed by MEMBER
            // key — capture refines a group anchor into the exact member
            // the user reads, and the correction uses the same member's
            // live position. While this member is the RETAINED anchor,
            // exactly one chatDoc position reporter rides along — the
            // precise "re-measure" wake for ancestor rearrangements
            // and refinements; unretained rows carry nothing extra.
            #if canImport(UIKit)
            var probe = AnyView(ChatMeasurePointView(key: key, registry: io.registry)
                .allowsHitTesting(false))
            if key == retainedAnchorKey {
                probe = AnyView(probe.background(
                    ChatAnchorPositionReporter(rowKey: key, controller: controller)))
            }
            return probe
            #else
            return nil
            #endif
        }
        return ScrollViewReader { proxy in
            controller.scrollToRow = { key in
                withAnimation(nil) {
                    proxy.scrollTo(key, anchor: .top)
                }
            }
            return ScrollView {
                VStack(spacing: 0) {
                // The probe binds the transcript's OWN scroll surface by
                // ancestor walk — correct by construction even when the
                // window hosts other scroll surfaces.
                TranscriptScrollProbe(
                    foundUIKit: { scroll in
                        #if canImport(UIKit)
                        if let scroll = scroll as? UIScrollView {
                            // The IO assignment comes FIRST: the
                            // attach's initial geometry delivery must
                            // already see the measurement channel.
                            controller.io = io
                            io.attach(scroll: scroll, controller: controller)
                        }
                        #endif
                    },
                    foundMac: { surface in
                        #if canImport(AppKit)
                        controller.io = io
                        io.attach(surface: surface, controller: controller)
                        #endif
                    })
                    .allowsHitTesting(false)
                LazyVStack(alignment: .leading, spacing: 4) {
                    transcriptEmptyState
                    if hasMoreHistory
                        || (model.historyCursors[sessionId] == nil
                            && model.historyEndFailed(sessionId, end: "newest")) {
                        olderButton
                    }
                    transcriptRows
                    if let engine, engine.activeTurnId != nil {
                        StatusLineView(engine: engine)
                            .id("statusline")
                    }

                    // Bottom sentinel: its visibility feeds the policy —
                    // layout-caused disappearances after self-ordered
                    // scrolls are absorbed inside the machine; a genuine
                    // user scroll away unpins.
                    Color.clear
                        .frame(height: 1)
                        .id("bottom")
                        .onAppear { policy.sentinelAppeared() }
                        .onDisappear { policy.sentinelDisappeared() }
                }
                .scrollTargetLayout()
                }
                .frame(maxWidth: 760)
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .frame(maxWidth: .infinity)
                .coordinateSpace(name: "chatDoc")
            }
            .scrollPosition(id: $scrollPosition, anchor: .top)
            #if canImport(UIKit)
            // VoiceOver 原生分页 (§4): the action arrives on the
            // transcript's real scroll element and is forwarded ONCE to
            // the native scroll view — the controller arms the input
            // token, the native Bool is the acceptance truth, and both
            // directions keep the platform's own paging, edge feedback
            // and rubber-banding. No VoiceOver-enablement assumptions.
            .accessibilityScrollAction { edge in
                let mapped: ChatScrollController.ChatScrollEdge
                switch edge {
                case .top: mapped = .top
                case .bottom: mapped = .bottom
                case .leading: mapped = .leading
                case .trailing: mapped = .trailing
                default: return
                }
                _ = controller.voiceOverScrollAction(mapped)
            }
            #endif
            // 吞上翻修复: dragging content down (toward older rows)
            // unpins immediately even while growth absorptions are
            // pending — the sentinel path alone cannot tell the two
            // disappearance causes apart.
            .simultaneousGesture(
                DragGesture(minimumDistance: 8)
                    .onChanged { value in
                        if value.translation.height > 24 {
                            policy.userDraggedTowardOlder()
                        }
                    }
            )
            .onChange(of: rows.map(\.key)) { _, _ in
                // A mutation can displace the reader: capture the
                // pre-mutation anchor for the re-key resolution.
                // Following the bottom is NOT driven by this key
                // stream — a pure prepend never participates in bottom
                // policy (§8.3); the last-row channels below own it.
                controller.rowsMutated(rows: rows, position: $scrollPosition)
                controller.reanchorIfNeeded(rows: rows, position: $scrollPosition)
            }
            .onChange(of: rows.last?.key) { _, _ in
                followBottomIfPinned(position: $scrollPosition)
            }
            .onChange(of: rows.last?.length ?? 0) { _, _ in
                followBottomIfPinned(position: $scrollPosition)
            }
            .onChange(of: focusedRowKey) { _, key in
                let order = Dictionary(uniqueKeysWithValues:
                    rows.enumerated().map { ($0.element.key, $0.offset) })
                controller.voiceOverFocusChanged(to: key, order: order)
            }
            .onChange(of: model.historyCursors[sessionId]) { _, _ in
                controller.historyCursorAdvanced()
            }
            .onChange(of: model.historyWindowRevisions[sessionId]) { _, _ in
                controller.machine.windowReplaced()
            }
            .onChange(of: visible, initial: true) { _, nowVisible in
                reportVisibility(nowVisible)
                // Unocclusion is a visibility transition of the single
                // source: re-measure intersecting delegation rows now —
                // never waiting for scrolling or preference changes.
                controller.workerVisibilityKick()
            }
            .onAppear {
                // The validator installs BEFORE the first visibility
                // report so this mount's token is the current one the
                // report is scoped to.
                controller.installInputValidator()
                reportVisibility(visible)
                controller.workerVisibilityKick()
            }
            .onDisappear {
                reportVisibility(false)
                controller.uninstallInputValidator()
                #if canImport(UIKit)
                io.detach()
                #elseif canImport(AppKit)
                io.detach()
                #endif
            }
        }
    }

    /// §4 跟随: only the LAST row's key or length — a prepended page
    /// never looks like new tail content. Following requires the
    /// pinned user at the bottom; growth while unpinned moves nothing.
    private func followBottomIfPinned(position: Binding<String?>) {
        if policy.contentChanged(active: visible) == .followBottom {
            // Following wins over anchor restoration: a pinned reader
            // never notices the mutation.
            controller.cancelAnchorForFollow()
            position.wrappedValue = "bottom"
        }
    }

    /// The view's visibility transition and the model's bookkeeping
    /// are ONE synchronous sequence: hiding cancels every not-yet-
    /// dispatched demand inside the model, and the machine's latch
    /// releases in the same breath when the cancellation really
    /// happened (§8.3).
    private func reportVisibility(_ visible: Bool) {
        // Superseded mounts never write: a replaced surface's late
        // lifecycle events leave the live surface's truth untouched.
        guard model.transcriptSurfaceTokenIsCurrent(sessionId: sessionId,
                                                    token: controller.validatorToken) else { return }
        controller.visibilityChanged(visible)
        if model.syncTranscriptVisibility(sessionId: sessionId, visible: visible), !visible {
            controller.machine.demandCancelled()
        }
    }

    /// Whether the older end's read failed — the top button becomes
    /// the retry (§4 失败: 不自动重试,按钮总能到最早).
    private var olderFailed: Bool {
        model.historyEndFailed(sessionId, end: "older")
    }

    @ViewBuilder
    private var transcriptEmptyState: some View {
        if rows.isEmpty {
            // The empty transcript is an honest state, not a void:
            // fresh sessions and fully-undone ones look the same (§7),
            // and stale cached rows paint beneath a stale marker.
            Text(model.historyStale.contains(sessionId)
                 ? "正在重新同步历史…"
                 : "还没有消息")
                .font(.system(size: DSTheme.Font.sm))
                .foregroundStyle(DSTheme.ink3(scheme))
                .frame(maxWidth: .infinity)
                .padding(.vertical, 24)
        } else if model.historyStale.contains(sessionId) {
            Text("历史可能已过期，正在重新同步…")
                .font(.system(size: DSTheme.Font.xs))
                .foregroundStyle(DSTheme.ink4(scheme))
                .frame(maxWidth: .infinity)
                .padding(.vertical, 4)
        }
    }

    @ViewBuilder
    private var olderButton: some View {
        // §8.3a: the in-chat affordance retries whichever end actually
        // failed — a cold first read that failed before any page
        // loaded offers the newest retry here even after the banner
        // was dismissed (the × is presentation-only). With no failure
        // it is the ordinary older-page button.
        let newestEndFailed = model.historyEndFailed(sessionId, end: "newest")
        let noPageLoaded = model.historyCursors[sessionId] == nil
        let retryNewest = newestEndFailed && noPageLoaded
        Button(retryNewest ? "重试加载消息"
               : olderFailed ? "重试加载更早的消息" : "加载更早的消息") {
            // Decision and registration share the CLICK instant's
            // visibility epoch (§8.3): whatever hop the registration
            // takes, an occlusion between the press and it voids the
            // demand instead of sneaking a read onto the wire.
            let clickEpoch = model.transcriptVisibilityEpochs[sessionId] ?? 0
            if retryNewest {
                Task {
                    await model.retryHistoryRead(sessionId: sessionId,
                                                 end: "newest", epoch: clickEpoch)
                }
                return
            }
            // A deliberate press is a new intent chain whose cursor the
            // machine latches exactly like an automatic fire — button
            // and gesture share the ONE in-flight cursor (§8.3), and
            // the button can always walk to the earliest page.
            controller.machine.manualFire(
                cursor: model.historyCursors[sessionId],
                revision: model.historyWindowRevisions[sessionId] ?? 0)
            controller.rowCountAtFire = controller.liveRowCount
            if olderFailed {
                Task {
                    await model.retryHistoryRead(sessionId: sessionId,
                                                 end: "older", epoch: clickEpoch)
                }
            } else {
                model.registerOlderDemand(sessionId: sessionId,
                                          epoch: clickEpoch, automatic: false)
            }
        }
        .font(.system(size: DSTheme.Font.sm))
        .foregroundStyle(DSTheme.ink3(scheme))
        .frame(minHeight: 44)
        .frame(maxWidth: .infinity)
        .accessibilityHint(retryNewest ? "重新读取最近的消息"
                           : olderFailed ? "重新加载更早的历史" : "加载更早的历史")
    }

    /// The transcript rows and the inline question cards — extracted so
    /// the type checker faces small expressions instead of the entire
    /// lazy stack at once (iOS compile times out otherwise).

    private func topRowMeasurement(key: String, retained: String?) -> AnyView {
        #if canImport(UIKit)
        if key == retained {
            return AnyView(ChatMeasurePointView(key: key, registry: io.registry)
                .allowsHitTesting(false)
                .background(ChatAnchorPositionReporter(rowKey: key, controller: controller)))
        }
        return AnyView(ChatMeasurePointView(key: key, registry: io.registry)
            .allowsHitTesting(false))
        #else
        return AnyView(EmptyView())
        #endif
    }

    @ViewBuilder
    private var transcriptRows: some View {
        ForEach(rows) { row in
            rowView(row)
                .id(row.key)
                // The row's own measurement probe: mounted exactly while
                // the row renders, weakly registered by stable key, read
                // only inside the controller's sampling passes. While the
                // row is the retained anchor, exactly one chatDoc position
                // reporter rides along (no extra cost on other rows).
                .background(topRowMeasurement(key: row.key, retained: controller.retainedAnchor.key))
                .accessibilityFocused($focusedRowKey, equals: row.key)
        }
        // Inline answerable question cards in the transcript flow
        // (errata §2) — the same strict (taskId, generation, requestId)
        // identity as the sheet.
        if let engine {
            ForEach(engine.questionOrder, id: \.self) { key in
                if let question = engine.pendingQuestions[key] {
                    QuestionCard(model: model, sessionId: sessionId,
                               key: key, question: question)
                        .padding(8)
                        .background(DSTheme.tile(scheme))
                        .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.md))
                        .id("question:" + key.storageId)
                }
            }
        }
    }

    /// v8: a worker is running while its phase is nonterminal —
    /// waiting is derived from open questions, never a stored string.
    private static func workerRunning(_ worker: SyncEngine.WorkerActivity) -> Bool {
        !worker.phase.isTerminal
    }

    /// Port of desktop's latestActivity (store/timeline/workers.ts): the
    /// latest tool title, thinking, notice or the last non-empty text
    /// line of the worker's activity.
    private func latestActivity(_ worker: SyncEngine.WorkerActivity) -> String {
        guard let entry = worker.entries.last else { return "" }
        switch entry {
        case let .tool(tool):
            return tool.title
        case .thinking:
            return Self.workerRunning(worker) ? "思考中…" : "思考"
        case let .notice(text):
            return text
        case let .text(text):
            return text
                .split(omittingEmptySubsequences: false, whereSeparator: \.isNewline)
                .last { line in line.contains(where: { $0.isLetter || $0.isNumber }) }
                .map(String.init) ?? ""
        }
    }

    @ViewBuilder
    private func rowView(_ row: RowsReducer.DisplayRow) -> some View {
        if case let .delegation(_, taskId, tool) = row {
            // Live worker fields only with proven unique per-call
            // attribution AND only while the worker is actually running:
            // a finished/failed entry is previous evidence and must never
            // repaint an open call as ended; an unattributed or ambiguous
            // row never borrows anything (main review).
            let worker = tool.workerAttributed ? engine?.workers[taskId] : nil
            let running = worker.map { Self.workerRunning($0) } ?? false
            let latest = running ? worker.map { latestActivity($0) } : nil
            let questions = running
                ? (engine?.questionOrder.filter { $0.taskId == taskId }.count ?? 0)
                : 0
            // Per-row delegate metadata for the visibility pass: the
            // measured frame of THIS row key means this task id — the
            // pass never scans rows or history. Lazy subtrees that
            // never render install nothing and are never demanded.
            // Registration is a real view-lifecycle fact, never a
            // ViewBuilder side effect: WorkerRowRegistrationView in the
            // background installs/updates/removes the key→task mapping
            // at actual mount/update/dismantle and wakes measurement.
            let summaryObject = model.workerCards.summary(sessionId: sessionId, taskId: taskId)
            WorkerCardSummaryReading(summary: summaryObject) { summary in
                VStack(alignment: .leading, spacing: 0) {
                    DisplayRowView(row: row,
                                   workerState: running ? worker.map { WorkerFullscreenOverlay.phaseText($0.phase, waiting: questions > 0) } : nil,
                                   workerLatest: latest,
                                   workerQuestions: questions,
                                   workerProfile: summary.profile,
                                   workerCreatedAtMs: summary.createdAtMs,
                                   workerListStatus: summary.status,
                                   openWorker: openWorker,
                                   expansionMemory: controller.expansionMemory)
                    WorkerCardFailureLine(summary: summary) {
                        model.retryWorkerCardSummary(sessionId: sessionId, taskId: taskId)
                    }
                }
            }
            .background(WorkerRowRegistrationView(key: row.key, taskId: taskId,
                                                  controller: controller)
                .allowsHitTesting(false))
        } else {
            DisplayRowView(row: row, expansionMemory: controller.expansionMemory)
        }
    }
}

/// Desktop StatusLine.tsx: what the model does, step, elapsed time;
/// after a stop request, what the stop waits for.
struct StatusLineView: View {
    let engine: SyncEngine
    @Environment(\.colorScheme) private var scheme
    // The ticking clock actually drives rendering: elapsed and retry
    // countdown re-evaluate every second instead of freezing at whatever
    // instant the last model event arrived.
    @State private var now = Date()
    private let clock = Timer.publish(every: 1, on: .main, in: .common).autoconnect()

    private var modelText: String {
        guard let status = engine.modelStatus else { return "生成中" }
        let state = status["state"]?.string ?? ""
        switch state {
        case "reasoning": return "思考中"
        case "toolCall": return "调用 \(status["name"]?.string ?? "")"
        case "waiting": return "等待模型响应 \(Int(status["elapsedSecs"]?.number ?? 0)) 秒"
        case "compressionRequired": return "压缩上下文"
        case "responseFailed": return "模型响应失败"
        case "retrying":
            let remaining = max(0, Int(ceil(((status["deadlineMs"]?.number ?? 0) - now.timeIntervalSince1970 * 1000) / 1000)))
            return "第 \(Int(status["attempt"]?.number ?? 0))/\(Int(status["maxAttempts"]?.number ?? 0)) 次尝试，\(remaining) 秒后重发"
        case "responseCompleted": return "执行工具调用"
        default: return "生成中"
        }
    }

    private var elapsedText: String {
        // Unit formatting pinned to the product development language: a
        // system in English or Arabic must not leak English/Arabic units
        // into the otherwise-Chinese status line. Measurement+UnitDuration
        // keep real inflection inside zh_CN; precision and the minute+rem
        // split are unchanged.
        guard let started = engine.activeTurnStartedAtMs else { return "" }
        let elapsed = max(0, now.timeIntervalSince1970 * 1000 - Double(started)) / 1000
        let fmt = MeasurementFormatter()
        fmt.unitStyle = .short
        fmt.unitOptions = .providedUnit
        fmt.locale = Locale(identifier: "zh_CN")
        fmt.numberFormatter.maximumFractionDigits = 0
        let seconds = Int(elapsed)
        if seconds < 60 {
            return fmt.string(from: Measurement(value: Double(seconds), unit: UnitDuration.seconds))
        }
        let minutes = seconds / 60
        let rem = seconds % 60
        let m = fmt.string(from: Measurement(value: Double(minutes), unit: UnitDuration.minutes))
        guard rem != 0 else { return m }
        let s = fmt.string(from: Measurement(value: Double(rem), unit: UnitDuration.seconds))
        return "\(m) \(s)"
    }

    var body: some View {
        HStack(spacing: 8) {
            let questions = engine.pendingQuestions.count
            if questions > 0 && !engine.stopRequested {
                Image(systemName: "questionmark.circle")
                    .foregroundStyle(DSTheme.warning(scheme))
            } else {
                ProgressView().controlSize(.small)
            }
            if engine.stopRequested {
                Text("正在停止：等待当前模型响应或工具结束")
                    .foregroundStyle(DSTheme.warning(scheme))
            } else if questions > 0 {
                Text("等你回答（问题数：\(questions)，见下方）")
                    .foregroundStyle(DSTheme.warning(scheme))
            } else {
                Text(modelText)
            }
            if let step = engine.activeTurnStep {
                Text("步序号：\(step)")
                    .foregroundStyle(DSTheme.ink4(scheme))
            }
            if !elapsedText.isEmpty {
                Text(elapsedText)
                    .foregroundStyle(DSTheme.ink4(scheme))
            }
            if let admin = engine.adminRunning {
                Text("· worker 操作：\(admin)")
                    .foregroundStyle(DSTheme.ink4(scheme))
                    .lineLimit(1)
            }
        }
        .font(.system(size: DSTheme.Font.sm))
        .foregroundStyle(DSTheme.ink3(scheme))
        .padding(.vertical, 8)
        .accessibilityElement(children: .combine)
        .onReceive(clock) { tick in now = tick }
    }
}


extension View {
    /// UIKit-only autocapitalization control, no-op on macOS so the
    /// shared sources build there too (errata §4).
    @ViewBuilder
    func ruagentNoAutocapitalization() -> some View {
        #if canImport(UIKit)
        self.textInputAutocapitalization(.never)
        #else
        self
        #endif
    }
}

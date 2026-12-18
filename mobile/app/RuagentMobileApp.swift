import SwiftUI
import UserNotifications
import RuagentMobile
import RuagentCore

/// Notification wiring (plan stop-notifications): APNs registration,
/// taps and foreground presentation. The delegate is installed BEFORE
/// the first frame — a cold-start tap response is delivered right after
/// launch and must never be missed; taps stage in the model and the
/// chat navigation consumes them exactly once.
final class AppDelegate: NSObject, UIApplicationDelegate, UNUserNotificationCenterDelegate {
    /// Set by the app entry once the model exists. Taps must NOT depend
    /// on it being installed yet: a cold-launch tap can arrive in the
    /// same runloop turn as process start, before `.task` runs — those
    /// are cached HERE (delegate-owned, not model-owned) and replayed
    /// the moment the model attaches. Nothing is ever dropped silently.
    static weak var model: AppModel?

    static func stageTap(projectKey: String, sessionId: String) {
        NotificationTapBus.stage(projectKey: projectKey, sessionId: sessionId, model: model)
    }

    /// Once the model exists the bus replays every absorbed cold tap.
    static func installModel(_ model: AppModel) {
        self.model = model
        NotificationTapBus.install(model: model)
    }

    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        UNUserNotificationCenter.current().delegate = self
        return true
    }

    // MARK: registration

    /// The APNs token as hex, uploaded to the daemon keyed by this
    /// device's own pairing identity. Rotation arrives through the same
    /// callback and the upload is idempotent server-side.
    func application(
        _ application: UIApplication,
        didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data
    ) {
        let token = deviceToken.map { String(format: "%02x", $0) }.joined()
        Task { @MainActor in
            // The token may arrive before a (re)connection exists —
            // rotation must not be lost: the model caches it and the
            // upload happens once the connection proves its identity.
            AppDelegate.model?.notePushToken(token)
        }
    }

    func application(
        _ application: UIApplication,
        didFailToRegisterForRemoteNotificationsWithError error: Error
    ) {
        Task { @MainActor in
            // Honest state, SEPARATE from the system permission truth
            // (a registration failure must never masquerade as or
            // overwrite it), no silent retry loop: the next
            // foregrounding re-drives through the one driver.
            AppDelegate.model?.notePushRegistrationFailed(error.localizedDescription)
        }
    }

    // MARK: presentation

    /// Foreground alerts stay perceivable (plan decision: no presence
    /// suppression) — banner + sound even while the user is inside the
    /// app, including the very session the notification is about.
    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        completionHandler([.banner, .sound])
    }

    // MARK: taps

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        let info = response.notification.request.content.userInfo
        let custom = (info["ruagent"] as? [String: Any])
            ?? info.reduce(into: [String: Any]()) { result, pair in
                if let key = pair.key as? String { result[key] = pair.value }
            }
        if let sid = custom["sid"] as? String, let pk = custom["pk"] as? String {
            AppDelegate.stageTap(projectKey: pk, sessionId: sid)
        }
        completionHandler()
    }
}

@main
struct RuagentMobileApp: App {
    @UIApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @StateObject private var model = RuagentMobile.makeModel()
    @Environment(\.scenePhase) private var scenePhase

    var body: some Scene {
        WindowGroup {
            RootView(model: model)
                // 开发期产品语言是简体中文，布局恒为从左到右：即使设备
                // 首选语言是阿拉伯语/希伯来语等 RTL 语言，界面也不镜像。
                .environment(\.layoutDirection, .leftToRight)
                .onChange(of: scenePhase) { _, phase in
                    // Foreground resume: reconnect when the socket died
                    // while suspended (the Mac keeps sessions running
                    // either way — this never stops anything).
                    if phase == .active {
                        model.sceneBecameActive()
                        refreshNotificationFacts()
                    } else {
                        // `.inactive` 与 `.background` 都算不活跃
                        // (复审 P2): 控制中心/来电/切换器期间同样不
                        // 派发、不落地回看 —— automatic recovery only
                        // runs while foreground either way.
                        model.sceneBecameInactive()
                    }
                }
                .task {
                    model.isPushBuild = PushCapability.isPushBuild
                    // SwiftUI's onChange never fires for the INITIAL
                    // value: a cold launch straight into the background
                    // (the system woke the app for a push) must apply
                    // the real starting phase explicitly, or the model
                    // would keep its foreground default and present
                    // live alerts where the product forbids them.
                    if scenePhase != .active {
                        model.sceneBecameInactive()
                    } else if scenePhase == .active {
                        model.sceneBecameActive()
                    }
                    model.requestRegistration = {
                        UIApplication.shared.registerForRemoteNotifications()
                    }
                    model.requestSystemPermission = {
                        let center = UNUserNotificationCenter.current()
                        do {
                            let granted = try await center.requestAuthorization(options: [.alert, .sound])
                            return granted ? "authorized" : "denied"
                        } catch {
                            // Honest unknown, never a guessed denial
                            // and never a silent success.
                            return "unknown"
                        }
                    }
                    AppDelegate.installModel(model)
                    installLocalAlertSink()
                    refreshNotificationFacts()
                    // Launch: reconnect the last stored device.
                    let defaults = UserDefaults.standard
                    if let host = defaults.string(forKey: "ruagent.lastServer"),
                       let deviceId = defaults.string(forKey: "ruagent.lastDevice") {
                        await model.reconnect(host: host, deviceId: deviceId)
                    }
                }
        }
    }

    /// The production sink of in-app terminal alerts (unconfigured APNs
    /// only — the model gates that): a real local notification with the
    /// same opaque locator ids the tap router consumes.
    private func installLocalAlertSink() {
        model.localAlertSink = { id, body, projectKey, sessionId in
            let content = UNMutableNotificationContent()
            content.title = "ruagent"
            content.body = body
            content.sound = .default
            content.threadIdentifier = sessionId
            content.userInfo = ["ruagent": ["nid": id, "sid": sessionId, "pk": projectKey]]
            let request = UNNotificationRequest(identifier: id, content: content, trigger: nil)
            UNUserNotificationCenter.current().add(request) { error in
                if let error {
                    NSLog("ruagent: local alert failed: %@", error.localizedDescription)
                }
            }
        }
    }

    /// The local permission truth and — when the user already allowed
    /// notifications and the daemon can actually push — a fresh APNs
    /// registration. Registration is re-requested on foregrounding
    /// because tokens rotate; the upload is idempotent server-side.
    /// The system permission DIALOG is never triggered here: only the
    /// explicit settings button asks.
    private func refreshNotificationFacts() {
        UNUserNotificationCenter.current().getNotificationSettings { settings in
            Task { @MainActor in
                switch settings.authorizationStatus {
                case .notDetermined: model.notificationPermission = "notDetermined"
                case .denied: model.notificationPermission = "denied"
                case .authorized: model.notificationPermission = "authorized"
                case .provisional: model.notificationPermission = "provisional"
                case .ephemeral: model.notificationPermission = "ephemeral"
                @unknown default: model.notificationPermission = "unknown"
                }
                // ONE driver decides everything (errata round 5): this
                // foregrounding is merely a trigger — the driver itself
                // checks the build capability, the permission, the
                // connection and the server APNs state, and either
                // requests the system registration, reports a plain
                // build's lost capability, or does nothing.
                model.drivePushRegistration()
            }
        }
    }
}

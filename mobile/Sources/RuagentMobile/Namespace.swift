import SwiftUI
import RuagentCore

/// App wiring. The `@main` entry lives in the Xcode app target (a
/// package library cannot own it); it calls `RuagentMobile.makeModel()`.
@MainActor
public enum RuagentMobile {
    /// Create the model and set the device name. Launch reconnect has
    /// exactly ONE entry point — the app target's `.task` (a second one
    /// here would fire twice at launch; `reconnect` is single-flight
    /// but the suppressed duplicate still serializes behind the first).
    public static func makeModel() -> AppModel {
        let store: any SecretStore = KeychainSecretStore()
        let model = AppModel(store: store)
        model.deviceName = Self.deviceName()
        // Cold start WITH stored hints begins in `restoring`: the shell
        // renders (project navigation + connecting banner), never the
        // pairing UI, and no session content before grants verify.
        let defaults = UserDefaults.standard
        if defaults.string(forKey: "ruagent.lastServer") != nil,
           defaults.string(forKey: "ruagent.lastDevice") != nil {
            model.beginRestoring()
        }
        return model
    }

    private static func deviceName() -> String {
        #if os(iOS)
        return UIDevice.current.name
        #else
        return Host.current().localizedName ?? "mac"
        #endif
    }
}

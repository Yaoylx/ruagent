const COMMANDS: &[&str] = &[
    "kernel_request",
    "kernel_subscribe",
    "memory_decide_confirmed",
    "session_delete_confirmed",
    "kernel_restart",
    "quit_confirmed",
    "open_local_path",
    "service_get_state",
    "service_open_login_items",
    "service_set_launch_at_login",
    "service_request_start",
    "service_request_stop",
    "service_request_restart",
    "service_repair_prefs",
    "service_reregister",
    "notify_auth_status",
    "notify_request_auth",
    "ui_get_language",
    "ui_set_language",
    "ui_get_appearance",
    "ui_set_appearance",
];

fn main() {
    // Listing the commands gives the app an ACL manifest: each command then
    // needs an explicit grant, which only the main window's capability has.
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("tauri build configuration");

    // The SMAppService bridge (macOS only): a small Objective-C file with a
    // C ABI, weak-linked so macOS < 13 degrades instead of crashing.
    #[cfg(target_os = "macos")]
    {
        cc::Build::new()
            .file("src/sm_bridge.m")
            .flag("-fobjc-arc")
            .compile("sm_bridge");
        cc::Build::new()
            .file("src/notify_bridge.m")
            .flag("-fobjc-arc")
            .compile("notify_bridge");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ServiceManagement");
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,UserNotifications");
    }
}

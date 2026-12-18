#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod control;
mod kernel;
mod lang;
mod launchctl;
mod memory_dialog;
mod notify;
mod notify_commands;
mod protocol_generated;
mod open_local;
mod prefs;
mod service;
mod service_commands;
mod session_dialog;
mod ui_appearance;
mod ui_language;
mod ui_prefs;

use kernel::{Kernel, ShellMessage};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::{AppHandle, Manager, RunEvent, WindowEvent, Wry};

/// macOS app menu in the effective UI language (ui-prefs.json resolution,
/// same as the WebView). Quit and Close are custom items: the predefined
/// Quit terminates without a chance to confirm, and Cmd+W only hides the
/// window so running sessions keep going (plan §8.2). Rebuilt on every
/// language change from `ui_set_language`.
fn menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let tr = crate::lang::tr;
    let app_menu = Submenu::with_items(
        app,
        "ruagent",
        true,
        &[
            &PredefinedMenuItem::about(app, Some(&tr("关于 ruagent")), None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::hide(app, Some(&tr("隐藏 ruagent")))?,
            &PredefinedMenuItem::hide_others(app, Some(&tr("隐藏其他")))?,
            &PredefinedMenuItem::show_all(app, Some(&tr("全部显示")))?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, "quit", tr("退出 ruagent"), true, Some("CmdOrCtrl+Q"))?,
        ],
    )?;
    let file = Submenu::with_items(
        app,
        &tr("文件"),
        true,
        &[
            &MenuItem::with_id(app, "new-session", tr("新会话"), true, Some("CmdOrCtrl+N"))?,
            &MenuItem::with_id(app, "close-window", tr("关闭窗口"), true, Some("CmdOrCtrl+W"))?,
        ],
    )?;
    let edit = Submenu::with_items(
        app,
        &tr("编辑"),
        true,
        &[
            &PredefinedMenuItem::undo(app, Some(&tr("撤销")))?,
            &PredefinedMenuItem::redo(app, Some(&tr("重做")))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::cut(app, Some(&tr("剪切")))?,
            &PredefinedMenuItem::copy(app, Some(&tr("拷贝")))?,
            &PredefinedMenuItem::paste(app, Some(&tr("粘贴")))?,
            &PredefinedMenuItem::select_all(app, Some(&tr("全选")))?,
        ],
    )?;
    let window = Submenu::with_items(
        app,
        &tr("窗口"),
        true,
        &[
            &PredefinedMenuItem::minimize(app, Some(&tr("最小化")))?,
            &PredefinedMenuItem::maximize(app, Some(&tr("缩放")))?,
        ],
    )?;
    Menu::with_items(app, &[&app_menu, &file, &edit, &window])
}

/// Rebuilds the menu in the current effective language. Called after every
/// `ui_set_language` write; failures are loud on stderr, never swallowed.
/// muda menu construction is AppKit work: it must happen on the main
/// thread, so the rebuild is dispatched there (the command handler itself
/// runs on a worker thread).
pub(crate) fn rebuild_menu(app: &AppHandle) {
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        if let Err(error) = menu(&handle).and_then(|menu| handle.set_menu(menu).map(|_| ())) {
            eprintln!("ruagent-desktop: cannot rebuild the menu: {error}");
        }
    }) {
        eprintln!("ruagent-desktop: cannot dispatch the menu rebuild: {error}");
    }
}

fn show_main(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        eprintln!("ruagent-desktop: the main window is gone");
        return;
    };
    for (what, result) in [
        ("show", window.show()),
        ("unminimize", window.unminimize()),
        ("focus", window.set_focus()),
    ] {
        if let Err(error) = result {
            eprintln!("ruagent-desktop: cannot {what} the main window: {error}");
        }
    }
}

fn hide_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main")
        && let Err(error) = window.hide()
    {
        eprintln!("ruagent-desktop: cannot hide the main window: {error}");
    }
}

fn menu_action(app: &AppHandle, id: &str) {
    match id {
        "quit" => app.state::<Kernel>().request_quit(app),
        "close-window" => hide_main(app),
        "new-session" => app.state::<Kernel>().notify(ShellMessage::NewSession),
        _ => {}
    }
}

fn main() {
    // Poster modes (plan stop-notifications): the daemon spawns this very
    // executable with `--notify-post`/`--notify-retract` to deliver system
    // banners under the app's own bundle identity while the GUI may be
    // quit. This runs BEFORE anything else — no AppKit, no window, no
    // focus grab — and the process exits immediately.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.as_slice() == ["--desktop-build-id"] {
        println!("{}", option_env!("RUAGENT_BUILD_ID").unwrap_or(""));
        return;
    }
    if let Some(code) = notify::poster_mode(&args) {
        std::process::exit(code);
    }
    // Before any thread starts: fix-path-env sets PATH from the login shell
    // so the kernel finds grok, pi and git when launched from Finder.
    let path_fixed = fix_path_env::fix();
    let kernel = Kernel::new();
    if let Err(error) = &path_fixed {
        kernel.refuse_start(crate::lang::tr_args(
            "不能从登录 shell 读取 PATH（fix-path-env）：{{v0}}。内核没有启动。",
            &[&error.to_string()],
        ));
    }
    let builder = tauri::Builder::default()
        .manage(service::Service::new())
        // Opening the app again (Finder, `open`) while it runs: the same as a
        // Dock click, it comes back and jumps to the oldest open question.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app);
            app.state::<Kernel>().notify_reopened();
        }))
        .plugin(tauri_plugin_window_state::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(kernel)
        .menu(menu)
        .on_menu_event(|app, event| menu_action(app, event.id().as_ref()))
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                hide_main(window.app_handle());
            }
            WindowEvent::Focused(focused) => {
                if !focused {
                    // Every deactivation path — native ⌘H, menu Hide,
                    // minimize, or simply focusing another app — funnels
                    // through this one event. It is THE activation
                    // boundary: no wrapper of ours can be bypassed.
                    window.app_handle().state::<Kernel>().note_deactivated();
                }
                window
                    .app_handle()
                    .state::<Kernel>()
                    .notify(ShellMessage::Focus { focused: *focused });
            }
            _ => {}
        })
        .setup(move |app| {
            // Order matters (plan nov29-mac-service): the service startup
            // sequence — the once-ever first-install registration+start —
            // runs FIRST; the daemon connection attempt happens only
            // after it settles, so a first install does not leave the
            // window sitting in "cannot connect" until a manual retry.
            // Everything else is observe+reconnect: reopening or focusing
            // NEVER launches the daemon.
            let service = app.state::<service::Service>().inner().clone_handle();
            let app_handle = app.handle().clone();
            let path_ok = path_fixed.is_ok();
            // Mark the pending startup BEFORE spawning, so any WebView
            // subscription — however early — knows the first connection
            // is being decided and waits instead of settling on the
            // never-attempted placeholder failure (cold-start race).
            // Notification click routing (plan stop-notifications): the UN
            // delegate is installed at the earliest point of GUI startup —
            // a cold-start click response arrives right after launch, and
            // the tap is staged until the webview subscribed (the kernel
            // channel). Consumed exactly once, never guessed.
            {
                let kernel_handle = app.handle().clone();
                crate::notify::install_gui(move |userinfo| {
                    if let Some(window) = kernel_handle.get_webview_window("main") {
                        for (what, result) in [
                            ("show", window.show()),
                            ("unminimize", window.unminimize()),
                            ("focus", window.set_focus()),
                        ] {
                            if let Err(error) = result {
                                eprintln!("ruagent-desktop: cannot {what} the main window: {error}");
                            }
                        }
                    }
                    kernel_handle
                        .state::<Kernel>()
                        .notify_tap(userinfo);
                });
            }
            app.state::<Kernel>().startup_begun();
            std::thread::Builder::new()
                .name("service-startup".into())
                .spawn(move || {
                    if path_ok {
                        service.startup_sequence();
                        // start_with_subscriber: connect, initialize if the
                        // window already subscribed, push the settled
                        // status — either order converges on initialized.
                        app_handle
                            .state::<Kernel>()
                            .start_with_subscriber(&app_handle);
                    } else {
                        // PATH repair failed: no connection is coming;
                        // settle subscribers now instead of letting them
                        // wait for a completion that will never happen.
                        app_handle
                            .state::<Kernel>()
                            .startup_settled_without_connect();
                    }
                })
                .map_err(|error| {
                    eprintln!("ruagent-desktop: service startup thread: {error}");
                    error
                })?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            kernel::kernel_request,
            kernel::kernel_subscribe,
            kernel::memory_decide_confirmed,
            kernel::session_delete_confirmed,
            kernel::kernel_restart,
            kernel::quit_confirmed,
            open_local::open_local_path,
            service_commands::service_get_state,
            service_commands::service_open_login_items,
            service_commands::service_set_launch_at_login,
            service_commands::service_request_start,
            service_commands::service_request_stop,
            service_commands::service_request_restart,
            service_commands::service_repair_prefs,
            service_commands::service_reregister,
            notify_commands::notify_auth_status,
            notify_commands::notify_request_auth,
            ui_appearance::ui_get_appearance,
            ui_appearance::ui_set_appearance,
            ui_language::ui_get_language,
            ui_language::ui_set_language,
        ]);
    let app = builder
        .build(tauri::generate_context!())
        .expect("error while building the ruagent desktop app");
    app.run(|app, event| {
        if let RunEvent::Reopen {
            has_visible_windows: false,
            ..
        } = event
        {
            show_main(app);
            app.state::<Kernel>().notify_reopened();
        }
    });
}

//! Terminal-state notification support of the shell (plan
//! stop-notifications): the one-shot poster modes the daemon spawns
//! (`--notify-post` / `--notify-retract`) and the GUI-side click routing.
//! Poster modes run BEFORE any AppKit/Tauri initialization — plain
//! UserNotifications on a bounded runloop, no dock icon, no focus grab —
//! and exit with an honest status. Authorization is never requested
//! implicitly: the daemon only posts, and the GUI's user-initiated
//! button is the single caller of the system request dialog.

use serde::Deserialize;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::mpsc;

type TextCompletion = extern "C" fn(*mut c_void, *const c_char);
type FlagCompletion = extern "C" fn(*mut c_void, c_int);
type TapHandler = extern "C" fn(*const c_char);

unsafe extern "C" {
    fn ru_notify_install(handler: TapHandler);
    fn ru_notify_take_pending_tap() -> *mut c_char;
    fn ru_notify_free_string(text: *mut c_char);
    fn ru_notify_post(
        identifier: *const c_char,
        body: *const c_char,
        thread: *const c_char,
        userinfo_json: *const c_char,
        completion: TextCompletion,
        context: *mut c_void,
    );
    fn ru_notify_retract(identifiers: *const *const c_char, count: c_int);
    fn ru_notify_authorization(completion: TextCompletion, context: *mut c_void);
    fn ru_notify_request_authorization(completion: FlagCompletion, context: *mut c_void);
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after: bool) -> i32;
    static kCFRunLoopDefaultMode: *const c_void;
}

/// The poster invocation payload the daemon sends (kernel `notify/macos.rs`).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PosterPost {
    notice_id: String,
    body: String,
    session_id: String,
    project_key: String,
    kind: String,
    thread_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PosterRetract {
    notice_ids: Vec<String>,
}

// The completion context is a heap-allocated channel sender; the C side
// calls back exactly once, on a runloop or system queue.
extern "C" fn post_done(context: *mut c_void, error: *const c_char) {
    let sender = unsafe { Box::from_raw(context as *mut mpsc::Sender<Option<String>>) };
    let message = if error.is_null() {
        None
    } else {
        let text = unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned();
        unsafe { ru_notify_free_string(error as *mut c_char) };
        Some(text)
    };
    let _ = sender.send(message);
}

extern "C" fn text_done(context: *mut c_void, text: *const c_char) {
    let sender = unsafe { Box::from_raw(context as *mut mpsc::Sender<String>) };
    let text = if text.is_null() {
        "unknown".to_owned()
    } else {
        unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned()
    };
    let _ = sender.send(text);
}

extern "C" fn flag_done(context: *mut c_void, flag: c_int) {
    let sender = unsafe { Box::from_raw(context as *mut mpsc::Sender<bool>) };
    let _ = sender.send(flag != 0);
}

/// Spins the main runloop in short slices until the receiver produces or
/// the timeout elapses: UN completions are runloop/system-queue callbacks.
fn spin_until<R>(receiver: &mpsc::Receiver<R>, seconds: u64) -> Option<R> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    loop {
        if let Ok(value) = receiver.try_recv() {
            return Some(value);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, false) };
    }
}

/// `--notify-post <json>`: one banner, then exit. Exit 0 when the system
/// accepted the request; 1 on bad input, post failure or timeout. Stdout
/// carries the machine-readable outcome for the daemon's log.
pub fn poster_post(json: &str) -> i32 {
    let payload: PosterPost = match serde_json::from_str(json) {
        Ok(payload) => payload,
        Err(error) => {
            eprintln!("ruagent-desktop --notify-post: invalid payload: {error}");
            return 1;
        }
    };
    unsafe { ru_notify_install(tap_noop) };
    // Authorization is verified AT DELIVERY TIME by the poster itself
    // (the system is the only honest source — the daemon cannot know):
    // denied or undetermined means no delivery, reported on stdout for
    // the daemon's log. Asking is never the poster's business — only the
    // GUI's explicit user-initiated button does that.
    let (auth_sender, auth_receiver) = mpsc::channel::<String>();
    let auth_context = Box::into_raw(Box::new(auth_sender)) as *mut c_void;
    unsafe { ru_notify_authorization(text_done, auth_context) };
    match spin_until(&auth_receiver, 3).as_deref() {
        Some("authorized") | Some("provisional") => {}
        other => {
            println!("unauthorized: {}", other.unwrap_or("timeout"));
            return 2;
        }
    }
    let userinfo = serde_json::json!({
        "nid": payload.notice_id,
        "sid": payload.session_id,
        "pk": payload.project_key,
        "k": payload.kind,
    })
    .to_string();
    let cstring = |text: String| CString::new(text).unwrap_or_else(|_| CString::new("x").unwrap());
    let identifier = cstring(payload.notice_id);
    let body = cstring(payload.body);
    let thread = cstring(payload.thread_id);
    let userinfo = cstring(userinfo);
    let (sender, receiver) = mpsc::channel::<Option<String>>();
    let context = Box::into_raw(Box::new(sender)) as *mut c_void;
    unsafe {
        ru_notify_post(
            identifier.as_ptr(),
            body.as_ptr(),
            thread.as_ptr(),
            userinfo.as_ptr(),
            post_done,
            context,
        );
    }
    match spin_until(&receiver, 5) {
        Some(None) => {
            println!("posted");
            0
        }
        Some(Some(error)) => {
            println!("error: {error}");
            1
        }
        None => {
            // The context leaks on timeout — the process exits right
            // after, and a wedged UN call must not hang the poster.
            println!("timeout");
            1
        }
    }
}

extern "C" fn tap_noop(_json: *const c_char) {}

/// `--notify-retract <json>`: withdraw delivered banners by notice id.
pub fn poster_retract(json: &str) -> i32 {
    let payload: PosterRetract = match serde_json::from_str(json) {
        Ok(payload) => payload,
        Err(error) => {
            eprintln!("ruagent-desktop --notify-retract: invalid payload: {error}");
            return 1;
        }
    };
    let ids: Vec<CString> = payload
        .notice_ids
        .iter()
        .filter_map(|id| CString::new(id.clone()).ok())
        .collect();
    let pointers: Vec<*const c_char> = ids.iter().map(|id| id.as_ptr()).collect();
    unsafe {
        ru_notify_retract(pointers.as_ptr(), pointers.len() as c_int);
    }
    // Retraction is submitted synchronously into UN; one short runloop
    // spin lets the xpc flush before the process exits.
    let (_sender, receiver) = mpsc::channel::<Option<String>>();
    let _ = spin_until(&receiver, 1);
    println!("retracted");
    0
}

/// Whether this process was invoked in a poster mode; handled before any
/// other startup work (no AppKit, no fix-path, no window). Returns the
/// exit code when it was.
pub fn poster_mode(args: &[String]) -> Option<i32> {
    match args {
        [flag, json] if flag == "--notify-post" => Some(poster_post(json)),
        [flag, json] if flag == "--notify-retract" => Some(poster_retract(json)),
        [flag] if flag == "--notify-post" || flag == "--notify-retract" => {
            eprintln!("ruagent-desktop {flag}: missing JSON payload argument");
            Some(1)
        }
        _ => None,
    }
}

// ---------- GUI side: delegate, tap routing, authorization ----------

use std::sync::Mutex;

/// The GUI click route, in one lock. `Waiting`: no sink yet — every tap
/// queues in arrival order. `Ready`: the webview-forwarding sink owns
/// the clicks. The pre-merge TAP_SINK/STAGED_TAP pair had a check-then-
/// write window: route_tap could observe the empty sink, release the
/// lock, and only then write STAGED_TAP — after install_gui had already
/// drained it. That click was never delivered. One lock has no window:
/// the staging decision and the flip to Ready serialize on the same
/// acquisition.
enum TapRoute {
    Waiting(Vec<serde_json::Value>),
    Ready(Box<dyn Fn(serde_json::Value) + Send>),
}

static TAP_ROUTE: Mutex<TapRoute> = Mutex::new(TapRoute::Waiting(Vec::new()));

extern "C" fn tap_callback(json: *const c_char) {
    if json.is_null() {
        return;
    }
    let text = unsafe { CStr::from_ptr(json) }.to_string_lossy().into_owned();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    route_tap(value);
}

fn route_tap(value: serde_json::Value) {
    // The sink only emits into the webview channel — a short non-reentrant
    // call, safe to make under the lock. The decision (stage or deliver)
    // and the state flip of install_sink serialize on this one lock, so
    // no tap can slip between them.
    let mut guard = TAP_ROUTE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match &mut *guard {
        TapRoute::Ready(sink) => sink(value),
        TapRoute::Waiting(taps) => taps.push(value),
    }
}

/// The sink-installation half of install_gui: flips the route to Ready
/// and delivers every staged tap in order — all inside the SAME lock
/// acquisition. A tap racing the installation either entered the drained
/// Vec before the flip (delivered here, ahead of it) or blocks on the
/// lock and is delivered by the sink directly after it. Either way it
/// is consumed exactly once, in order.
fn install_sink(sink: impl Fn(serde_json::Value) + Send + 'static) {
    let mut guard = TAP_ROUTE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let staged = match &mut *guard {
        TapRoute::Waiting(taps) => std::mem::take(taps),
        // A second installation replaces the sink; nothing can be staged
        // in the Ready state, so there is nothing to deliver.
        TapRoute::Ready(_) => Vec::new(),
    };
    *guard = TapRoute::Ready(Box::new(sink));
    if let TapRoute::Ready(sink) = &*guard {
        for value in staged {
            sink(value);
        }
    }
}

/// GUI startup: installs the UN delegate (early — a cold-start click is
/// delivered right after launch) and the sink taps route into. Anything
/// staged before the sink existed (by the ObjC layer or the Rust layer)
/// is delivered immediately: the click is consumed exactly once.
pub fn install_gui(sink: impl Fn(serde_json::Value) + Send + 'static) {
    // The ObjC half first: install the delegate/handler and forward the
    // ObjC-staged cold-start tap into the one route — it queues ahead of
    // everything the Rust side staged, and the drain below delivers it.
    // UNUserNotificationCenter raises NSInternalInconsistencyException in
    // an unbundled executable (SIGABRT, verified), which is why this half
    // cannot run in cargo tests; the routing half they cover is
    // install_sink, and it is exactly the code production runs here.
    unsafe {
        ru_notify_install(tap_callback);
        let staged = ru_notify_take_pending_tap();
        if !staged.is_null() {
            let text = CStr::from_ptr(staged).to_string_lossy().into_owned();
            ru_notify_free_string(staged);
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                route_tap(value);
            }
        }
    }
    install_sink(sink);
}

/// The system's current authorization truth (async: the answer arrives on
/// a system queue, not the runloop).
pub fn authorization_status() -> mpsc::Receiver<String> {
    let (sender, receiver) = mpsc::channel::<String>();
    let context = Box::into_raw(Box::new(sender)) as *mut c_void;
    unsafe { ru_notify_authorization(text_done, context) };
    receiver
}

/// The explicit, user-initiated authorization request (GUI button only).
pub fn request_authorization() -> mpsc::Receiver<bool> {
    let (sender, receiver) = mpsc::channel::<bool>();
    let context = Box::into_raw(Box::new(sender)) as *mut c_void;
    unsafe { ru_notify_request_authorization(flag_done, context) };
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TAP_ROUTE is a process-global: the two scenarios serialize on this
    /// mutex and reset the route explicitly, so neither inherits the
    /// other's Ready state regardless of the order the harness picks.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn reset_route() {
        *TAP_ROUTE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = TapRoute::Waiting(Vec::new());
    }

    /// Taps staged before the sink exists are delivered in order when it
    /// installs. install_sink is exactly the lock-critical half of
    /// install_gui — the ObjC half (ru_notify_install) raises in an
    /// unbundled executable and cannot run under cargo test at all.
    #[test]
    fn staged_taps_deliver_in_order_when_the_sink_installs() {
        let _serialization = TEST_LOCK.lock().unwrap();
        reset_route();
        route_tap(serde_json::json!({"sid": "s-1", "order": 1}));
        route_tap(serde_json::json!({"sid": "s-2", "order": 2}));
        let (sender, receiver) = mpsc::channel::<serde_json::Value>();
        install_sink(move |value| {
            sender.send(value).unwrap();
        });
        let first = receiver.recv().unwrap();
        let second = receiver.recv().unwrap();
        assert_eq!(first["sid"], "s-1", "the first tap arrives first");
        assert_eq!(
            second["sid"], "s-2",
            "the second tap arrives second, in order"
        );
        assert!(
            receiver.try_recv().is_err(),
            "each tap is delivered exactly once — nothing more"
        );
    }

    /// After the sink is installed a tap delivers directly — nothing is
    /// staged, nothing is deferred.
    #[test]
    fn taps_after_installation_deliver_directly() {
        let _serialization = TEST_LOCK.lock().unwrap();
        reset_route();
        let (sender, receiver) = mpsc::channel::<serde_json::Value>();
        install_sink(move |value| {
            sender.send(value).unwrap();
        });
        route_tap(serde_json::json!({"sid": "s-3"}));
        let delivered = receiver.recv().unwrap();
        assert_eq!(delivered["sid"], "s-3", "the tap reaches the sink at once");
        assert!(
            receiver.try_recv().is_err(),
            "exactly one delivery — the tap is not also staged"
        );
    }
}

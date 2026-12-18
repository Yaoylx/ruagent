use super::*;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::path::PathBuf;
use ts_rs::{Config, TS, TypeVisitor};

/// One request method: its wire name and its params and result types.
pub(crate) trait Method {
    const NAME: &'static str;
    type Params: DeserializeOwned + TS + 'static;
    type Result: Serialize + TS + 'static;
}

/// TypeScript `<name>` of a type, plus the files to import for it.
fn ts_reference<T: TS + 'static + ?Sized>(cfg: &Config) -> (String, BTreeMap<String, PathBuf>) {
    struct Collect<'a>(&'a Config, BTreeMap<String, PathBuf>);
    impl TypeVisitor for Collect<'_> {
        fn visit<U: TS + 'static + ?Sized>(&mut self) {
            if let Some(path) = U::output_path() {
                self.1.insert(U::ident(self.0), path);
            }
        }
    }
    let mut collect = Collect(cfg, BTreeMap::new());
    match T::output_path() {
        Some(path) => {
            collect.1.insert(T::ident(cfg), path);
        }
        // `Vec<T>`, `Option<T>`: the name refers to the element type only,
        // which is a generic, not a dependency.
        None => T::visit_generics(&mut collect),
    }
    (T::name(cfg), collect.1)
}

/// The four static answers every dispatch gate asks about a method:
/// may a paired remote client call it, does it survive daemon drain,
/// may WebView content call it through the shell, and is it the
/// handshake itself. Declared once per method in the table below —
/// connection.rs and the desktop shell read the same rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Eligibility {
    pub remote: bool,
    pub drain: bool,
    pub webview: bool,
    pub handshake: bool,
}

macro_rules! methods {
    ($($ty:ident = $name:literal $([$($flag:ident),*])? : $params:ty => $result:ty;)*) => {
        /// One marker type per method (`m::SessionOpen`), apart from the
        /// wire types, which may share a name.
        pub(crate) mod m {
            use super::*;
            $(
                pub(crate) struct $ty;
                impl Method for $ty {
                    const NAME: &'static str = $name;
                    type Params = $params;
                    type Result = $result;
                }
            )*
        }

        /// Writes every params/result type and their dependencies into the
        /// config's output directory.
        pub(crate) fn export_method_types(cfg: &Config) -> Result<(), ts_rs::ExportError> {
            $(
                export_reachable::<$params>(cfg)?;
                export_reachable::<$result>(cfg)?;
            )*
            Ok(())
        }

        /// `methods.ts`: method name → params and result types, plus the
        /// eligibility views the shell types against.
        pub(crate) fn methods_ts(cfg: &Config) -> String {
            let mut imports = BTreeMap::new();
            let mut body = String::new();
            $(
                let (params, used) = ts_reference::<$params>(cfg);
                imports.extend(used);
                let (result, used) = ts_reference::<$result>(cfg);
                imports.extend(used);
                body.push_str(&format!(
                    "  {:?}: {{ params: {params}; result: {result} }};\n",
                    $name
                ));
            )*
            let mut text = render_map("ClientMethods", imports, &body);
            let native = NATIVE_ONLY
                .iter()
                .map(|name| format!("{:?}", name))
                .collect::<Vec<_>>()
                .join(" | ");
            text.push_str(&format!("\nexport type NativeOnlyMethod = {};", if native.is_empty() { "never".into() } else { native }));
            text.push_str("\nexport type WebviewMethod = Exclude<keyof ClientMethods, NativeOnlyMethod | \"initialize\">;\n");
            text
        }

        /// The four-dimensional static eligibility of one method, or
        /// `None` for a name the protocol does not know.
        pub(crate) fn eligibility(method: &str) -> Option<Eligibility> {
            match method {
                $(
                    $name => Some(Eligibility {
                        remote: methods!(@has remote $($($flag),*)?),
                        drain: methods!(@has drain $($($flag),*)?),
                        webview: methods!(@has webview $($($flag),*)?),
                        handshake: methods!(@has handshake $($($flag),*)?),
                    }),
                )*
                _ => None,
            }
        }

        /// The methods no WebView content may call — ordered as the
        /// method table declares them. The shell's kernel intercepts
        /// exactly these plus the handshake method.
        pub(crate) const NATIVE_ONLY: &[&str] = methods!(@collect_native $([$name $($($flag),*)?])*);
    };
    (@has $want:ident) => { false };
    (@has $want:ident $head:ident) => { stringify!($want) == stringify!($head) };
    (@has $want:ident $head:ident, $($tail:ident),+) => {
        (stringify!($want) == stringify!($head)) || methods!(@has $want $($tail),+)
    };
    // `NATIVE_ONLY` rows by exact flag sequence — the table writes flags
    // in alphabetical order, and an unlisted combination fails to compile,
    // which is the point: the eligibility vocabulary is closed. The
    // accumulator muncher keeps the elements inside one macro expansion,
    // since a macro in expression position cannot emit comma sequences.
    (@collect_native $([$name:literal $($flag:ident),*])*) => {
        methods!(@cn_acc [] $([$name $($flag),*])*)
    };
    (@cn_acc [$($acc:literal)*]) => { &[$($acc),*] };
    (@cn_acc [$($acc:literal)*] [$name:literal handshake] $($rest:tt)*) => {
        methods!(@cn_acc [$($acc)*] $($rest)*)
    };
    (@cn_acc [$($acc:literal)*] [$name:literal webview] $($rest:tt)*) => {
        methods!(@cn_acc [$($acc)*] $($rest)*)
    };
    (@cn_acc [$($acc:literal)*] [$name:literal drain, webview] $($rest:tt)*) => {
        methods!(@cn_acc [$($acc)*] $($rest)*)
    };
    (@cn_acc [$($acc:literal)*] [$name:literal remote, webview] $($rest:tt)*) => {
        methods!(@cn_acc [$($acc)*] $($rest)*)
    };
    (@cn_acc [$($acc:literal)*] [$name:literal drain, remote, webview] $($rest:tt)*) => {
        methods!(@cn_acc [$($acc)*] $($rest)*)
    };
    (@cn_acc [$($acc:literal)*] [$name:literal] $($rest:tt)*) => {
        methods!(@cn_acc [$($acc)* $name] $($rest)*)
    };
    (@cn_acc [$($acc:literal)*] [$name:literal drain] $($rest:tt)*) => {
        methods!(@cn_acc [$($acc)* $name] $($rest)*)
    };
    (@cn_acc [$($acc:literal)*] [$name:literal $($unknown:ident),+] $($rest:tt)*) => {
        compile_error!("unlisted eligibility flag combination — extend the @cn_acc arms")
    };
}

/// Exports `T` with its dependencies; a type without a file of its own
/// (`Vec<T>`, `Option<T>`) exports what it contains.
fn export_reachable<T: TS + 'static + ?Sized>(cfg: &Config) -> Result<(), ts_rs::ExportError> {
    struct Export<'a>(&'a Config, Option<ts_rs::ExportError>);
    impl TypeVisitor for Export<'_> {
        fn visit<U: TS + 'static + ?Sized>(&mut self) {
            if self.1.is_none() && U::output_path().is_some() {
                self.1 = U::export_all(self.0).err();
            }
        }
    }
    if T::output_path().is_some() {
        return T::export_all(cfg);
    }
    let mut export = Export(cfg, None);
    T::visit_generics(&mut export);
    T::visit_dependencies(&mut export);
    export.1.map_or(Ok(()), Err)
}

pub(crate) fn render_map(name: &str, imports: BTreeMap<String, PathBuf>, body: &str) -> String {
    let mut text = String::from(
        "// Generated by `ruagent app-server generate-ts`. Do not edit this file manually.\n",
    );
    for (ident, path) in imports {
        let module = path.with_extension("");
        text.push_str(&format!(
            "import type {{ {ident} }} from \"./{}\";\n",
            module.to_string_lossy()
        ));
    }
    text.push_str(&format!("\nexport type {name} = {{\n{body}}};\n"));
    text
}

methods! {
    Initialize = "initialize" [handshake]: InitializeParams => InitializeResult;
    ProjectList = "project/list" [drain, remote, webview]: NoParams => Vec<ProjectSummary>;
    SessionList = "session/list" [drain, remote, webview]: SessionListParams => Vec<SessionSummary>;
    SessionWindow = "session/window" [drain, remote, webview]: SessionWindowParams => SessionWindowResult;
    SessionHistory = "session/history" [drain, remote, webview]: SessionHistoryParams => SessionHistoryResult;
    SessionCreate = "session/create" [remote, webview]: SessionCreateParams => SessionCreateResult;
    SessionOpen = "session/open" [remote, webview]: SessionOpenParams => SessionIdResult;
    SessionAttach = "session/attach" [drain, remote, webview]: SessionIdParams => Snapshot;
    SessionDetach = "session/detach" [remote, webview]: SessionIdParams => SessionIdResult;
    SessionClose = "session/close" [webview]: SessionCloseParams => SessionCloseResult;
    // Kills every verified worker immediately and records `forced_exit` in
    // the session's events, then returns; the caller quits right after.
    SessionForceExit = "session/forceExit" [webview]: SessionIdParams => SessionIdResult;
    SessionRename = "session/rename" [webview]: SessionRenameParams => SessionIdResult;
    SessionArchive = "session/archive" [webview]: SessionRef => SessionIdResult;
    SessionDelete = "session/delete": SessionDeleteParams => SessionDeleteResult;
    // Local only: tail fork of a session. Remote clients get NOT_AUTHORIZED
    // at the dispatch gate because the method is absent from REMOTE_METHODS.
    SessionFork = "session/fork" [webview]: SessionForkParams => SessionForkResult;
    SessionClear = "session/clear" [webview]: SessionIdParams => SessionIdResult;
    TurnStart = "turn/start" [remote, webview]: TurnStartParams => TurnStartResult;
    TurnStop = "turn/stop" [remote, webview]: TurnStopParams => TurnStopResult;
    TurnUndo = "turn/undo" [webview]: TurnUndoParams => TurnUndoResult;
    // Model/effort switch of the CURRENT hosted session (iphone-brand-
    // and-model-1127, iphone-effort-1127): the handlers are hosted-
    // scoped, refuse while busy (begin_idle_op), validate the effort
    // against the registry, and publish the same durable model/changed
    // both ends consume. Every other admin/config mutation stays
    // local-only.
        ModelList = "model/list" [remote, webview]: SessionIdParams => Vec<ModelOption>;
    ModelSwitch = "model/switch" [remote, webview]: ModelSwitchParams => ModelChangeResult;
    ModelSetEffort = "model/setEffort" [remote, webview]: ModelSetEffortParams => ModelChangeResult;
    // The report is a local-only inspection document (v8): warnings,
    // paths and host details never cross the remote boundary. Remote
    // clients read `context/summary` instead.
    ContextReport = "context/report" [webview]: ContextReportParams => ContextReportResult;
    ContextSummary = "context/summary" [remote, webview]: SessionIdParams => ContextSummaryResult;
    ContextWorkingState = "context/workingState" [webview]: SessionIdParams => WorkingState;
    // The context projection is read-only and limited to the local WebView.
    ContextProjection = "context/projection" [webview]: ContextProjectionParams => crate::context::projection_view::ContextProjection;
    ContextProjectionItems = "context/projectionItems" [webview]: ContextProjectionItemsParams => ContextProjectionItemsResult;
    MemoryList = "memory/list" [remote, webview]: MemoryListParams => MemoryListResult;
    MemoryShow = "memory/show" [remote, webview]: MemoryShowParams => MemoryEntry;
    MemorySearch = "memory/search" [remote, webview]: MemorySearchParams => MemorySearchResult;
    MemoryDecide = "memory/decide": MemoryDecideParams => MemoryDecideResult;
    MemoryRevoke = "memory/revoke": MemoryDecideParams => MemoryRevokeResult;
    WorkerList = "worker/list" [remote, webview]: SessionIdParams => Vec<TaskSummary>;
    WorkerWindow = "worker/window" [remote, webview]: WorkerWindowParams => WorkerWindowResult;
    WorkerRows = "worker/rows" [remote, webview]: WorkerRowsParams => Vec<WorkerRow>;
    WorkerGet = "worker/get" [remote, webview]: WorkerTaskParams => TaskDetail;
    // The lookback carries exactly what the remote snapshot's activity
    // already carries (plan §4.1 strips paths, and fragment lines have
    // none of the daemon's own paths — they are the worker's persisted
    // display traffic the session member is entitled to).
        WorkerActivity = "worker/activity" [remote, webview]: WorkerActivityParams => WorkerActivityResult;
    WorkerRun = "worker/run" [webview]: WorkerRunParams => ControlSent;
    WorkerControl = "worker/control" [webview]: WorkerControlParams => ControlSent;
    WorkerAnswer = "worker/answer" [remote, webview]: WorkerAnswerParams => ControlSent;
    WorkerRecover = "worker/recover" [webview]: WorkerTaskParams => TaskDetail;
    WorkerManage = "worker/manage" [webview]: WorkerManageParams => AdminStartedResult;
    // Read-only panels (iphone-chat-mac-parity-1126): plans read is
    // grant-checked in the handler; memory reads run their remote
    // projection inside the handlers (project-scope only, no refresh
    // side effects); remote context facts come from `context/summary`,
    // never the local report.
        PlansList = "plans/list" [remote, webview]: PlansListParams => Vec<PlanFile>;
    PlansRead = "plans/read" [remote, webview]: PlansReadParams => PlanText;
    KernelStatus = "kernel/status" [drain, remote, webview]: NoParams => Vec<KernelSessionStatus>;
    KernelConfigGet = "kernel/config" [webview]: KernelConfigParams => KernelConfig;
    ProjectConfig = "project/config" [remote, webview]: ProjectConfigParams => RemoteProjectConfig;
    ProjectImport = "project/import" [webview]: ProjectImportParams => ImportedProject;
    ProjectGrant = "project/grant" [webview]: ProjectGrantParams => ProjectGrantRecord;
    ProjectRevoke = "project/revoke" [webview]: ProjectGrantParams => ProjectGrantParams;
    PairInvite = "pair/invite" [webview]: NoParams => PairInviteResult;
    PairStatus = "pair/status" [webview]: PairInviteIdParams => PairStatusResult;
    PairApprove = "pair/approve" [webview]: PairInviteIdParams => PairApproveResult;
    PairDeny = "pair/deny" [webview]: PairInviteIdParams => PairInviteIdParams;
    PairList = "pair/list" [webview]: NoParams => Vec<PairedDeviceSummary>;
    PairRevoke = "pair/revoke" [webview]: DeviceIdParams => DeviceIdParams;
    RemoteConfigure = "remote/configure" [webview]: RemoteConfigureParams => RemoteConfigResult;
    AccessStatus = "access/status" [webview]: NoParams => AccessStatusResult;
    // Terminal-state notifications (v7, plan stop-notifications): the
    // status projection is read-only; the registration methods bind to
    // the connection's own authenticated device id, never another's.
    // `notify/setMacBanner` stays local-only — it is the machine's own
    // banner switch, not a phone's business.
        NotifyStatus = "notify/status" [remote, webview]: NoParams => NotifyStatusResult;
    NotifySetMacBanner = "notify/setMacBanner" [webview]: NotifySetMacBannerParams => NotifyStatusResult;
    DevicePushRegister = "device/pushRegister" [remote, webview]: DevicePushRegisterParams => NotifyStatusResult;
    DevicePushEnabled = "device/pushEnabled" [remote, webview]: DevicePushEnabledParams => NotifyStatusResult;
    // Explicit end of push delivery for this device (errata round 4):
    // the registration is removed outright — not the switch flipped —
    // because the user asked to STOP receiving pushes on this device.
    // The user preference row of a mere toggle survives; unregister
    // means there is nothing left to carry.
    DevicePushUnregister = "device/pushUnregister" [remote, webview]: NoParams => NotifyStatusResult;
    DaemonStatus = "daemon/status" [drain, webview]: NoParams => DaemonStatusResult;
    // Stays reachable while draining: reconnecting after SIGTERM must
    // still reach the process-level escape (plan §9.4).
        DaemonForceExit = "daemon/forceExit" [drain, webview]: NoParams => DaemonForceExitResult;
    // The drain trigger and its retry knob: repeating it while draining
    // just nudges the existing drain. `daemon/activity` powers the
    // shell's blocking confirmation dialog and post-shutdown observation.
    // Local-only regardless of device pairing — lifecycle control never
    // crosses a remote connection.
        DaemonShutdown = "daemon/shutdown" [drain]: NoParams => DaemonShutdownResult;
    DaemonActivity = "daemon/activity" [drain, webview]: NoParams => DaemonActivityResult;
    // Dreaming (§3.5, introduced in protocol v6): the daemon's background wiki builder.
    // Local-only — no flag marks it remote, so a paired phone gets
    // NOT_AUTHORIZED regardless of its project grants, and `dream/changed`
    // is emitted to initialized local connections only. No remote grant
    // may carry the power to reconfigure memory policy or start model
    // execution on the host.
    DreamStatus = "dream/status" [webview]: DreamProjectParams => DreamStatusResult;
    DreamConfigure = "dream/configure" [webview]: DreamConfigureParams => DreamConfigureResult;
    DreamRun = "dream/run" [webview]: DreamProjectParams => DreamRunResult;
}

macro_rules! notifications {
    ($($name:literal : $params:ty;)*) => {
        /// Server → client notification wire names, in declaration order —
        /// the vocabulary pinned by the module test.
        #[cfg(test)]
        pub(crate) const NOTIFICATIONS: &[&str] = &[$($name),*];

        /// `notifications.ts`: notification name → params type.
        pub(crate) fn notifications_ts(cfg: &Config) -> String {
            let mut imports = BTreeMap::new();
            let mut body = String::new();
            $(
                let (params, used) = ts_reference::<$params>(cfg);
                imports.extend(used);
                body.push_str(&format!("  {:?}: {params};\n", $name));
            )*
            render_map("ServerNotifications", imports, &body)
        }
    };
}

notifications! {
    "session/event": SessionEventNotification;
    "session/lagged": SessionLaggedNotification;
    "catalog/changed": CatalogChangedNotification;
    "dream/changed": DreamChangedNotification;
    // Live terminal-state notices to authorized remote devices only
    // (plan stop-notifications errata). Live-only: no inbox, no replay.
    "notify/event": crate::protocol::Notice;
}

#[cfg(test)]
mod eligibility_tests {
    use super::*;

    fn assert_eligibility(method: &str, remote: bool, drain: bool, webview: bool, handshake: bool) {
        assert_eq!(
            eligibility(method),
            Some(Eligibility {
                remote,
                drain,
                webview,
                handshake,
            }),
            "eligibility of {method}"
        );
    }

    /// The frozen four-tuple of every method (remote, drain, webview,
    /// handshake) — today's gate behavior as literals, so the table can
    /// never drift silently.
    #[test]
    fn eligibility_table_matches_the_frozen_v7_gates() {
        assert_eligibility("initialize", false, false, false, true);
        assert_eligibility("project/list", true, true, true, false);
        assert_eligibility("session/list", true, true, true, false);
        assert_eligibility("session/window", true, true, true, false);
        assert_eligibility("session/history", true, true, true, false);
        assert_eligibility("session/create", true, false, true, false);
        assert_eligibility("session/open", true, false, true, false);
        assert_eligibility("session/attach", true, true, true, false);
        assert_eligibility("session/detach", true, false, true, false);
        assert_eligibility("session/close", false, false, true, false);
        assert_eligibility("session/forceExit", false, false, true, false);
        assert_eligibility("session/rename", false, false, true, false);
        assert_eligibility("session/archive", false, false, true, false);
        assert_eligibility("session/delete", false, false, false, false);
        assert_eligibility("session/fork", false, false, true, false);
        assert_eligibility("session/clear", false, false, true, false);
        assert_eligibility("turn/start", true, false, true, false);
        assert_eligibility("turn/stop", true, false, true, false);
        assert_eligibility("turn/undo", false, false, true, false);
        assert_eligibility("model/list", true, false, true, false);
        assert_eligibility("model/switch", true, false, true, false);
        assert_eligibility("model/setEffort", true, false, true, false);
        assert_eligibility("context/report", false, false, true, false);
        assert_eligibility("context/summary", true, false, true, false);
        assert_eligibility("context/workingState", false, false, true, false);
        assert_eligibility("context/projection", false, false, true, false);
        assert_eligibility("context/projectionItems", false, false, true, false);
        assert_eligibility("memory/list", true, false, true, false);
        assert_eligibility("memory/show", true, false, true, false);
        assert_eligibility("memory/search", true, false, true, false);
        assert_eligibility("memory/decide", false, false, false, false);
        assert_eligibility("memory/revoke", false, false, false, false);
        assert_eligibility("worker/list", true, false, true, false);
        assert_eligibility("worker/window", true, false, true, false);
        assert_eligibility("worker/rows", true, false, true, false);
        assert_eligibility("worker/get", true, false, true, false);
        assert_eligibility("worker/activity", true, false, true, false);
        assert_eligibility("worker/run", false, false, true, false);
        assert_eligibility("worker/control", false, false, true, false);
        assert_eligibility("worker/answer", true, false, true, false);
        assert_eligibility("worker/recover", false, false, true, false);
        assert_eligibility("worker/manage", false, false, true, false);
        assert_eligibility("plans/list", true, false, true, false);
        assert_eligibility("plans/read", true, false, true, false);
        assert_eligibility("kernel/status", true, true, true, false);
        assert_eligibility("kernel/config", false, false, true, false);
        assert_eligibility("project/config", true, false, true, false);
        assert_eligibility("project/import", false, false, true, false);
        assert_eligibility("project/grant", false, false, true, false);
        assert_eligibility("project/revoke", false, false, true, false);
        assert_eligibility("pair/invite", false, false, true, false);
        assert_eligibility("pair/status", false, false, true, false);
        assert_eligibility("pair/approve", false, false, true, false);
        assert_eligibility("pair/deny", false, false, true, false);
        assert_eligibility("pair/list", false, false, true, false);
        assert_eligibility("pair/revoke", false, false, true, false);
        assert_eligibility("remote/configure", false, false, true, false);
        assert_eligibility("access/status", false, false, true, false);
        assert_eligibility("notify/status", true, false, true, false);
        assert_eligibility("notify/setMacBanner", false, false, true, false);
        assert_eligibility("device/pushRegister", true, false, true, false);
        assert_eligibility("device/pushEnabled", true, false, true, false);
        assert_eligibility("device/pushUnregister", true, false, true, false);
        assert_eligibility("daemon/status", false, true, true, false);
        assert_eligibility("daemon/forceExit", false, true, true, false);
        assert_eligibility("daemon/shutdown", false, true, false, false);
        assert_eligibility("daemon/activity", false, true, true, false);
        assert_eligibility("dream/status", false, false, true, false);
        assert_eligibility("dream/configure", false, false, true, false);
        assert_eligibility("dream/run", false, false, true, false);
        assert_eq!(eligibility("no/such/method"), None);
    }

    #[test]
    fn notifications_are_the_five_live_channels_in_order() {
        assert_eq!(
            NOTIFICATIONS,
            [
                "session/event",
                "session/lagged",
                "catalog/changed",
                "dream/changed",
                "notify/event"
            ]
        );
    }

    #[test]
    fn native_only_is_the_webview_forbidden_minus_handshake_in_table_order() {
        // The definition: exactly the table rows with webview == false
        // and handshake == false, in table order. `initialize` is not
        // among them — the shell blocks it by HANDSHAKE_METHOD.
        assert_eq!(
            NATIVE_ONLY,
            [
                "session/delete",
                "memory/decide",
                "memory/revoke",
                "daemon/shutdown"
            ]
        );
    }
}

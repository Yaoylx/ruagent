/// stderr reporting that never panics: on a terminal hangup the
/// stderr fd is dead weight, and `eprintln!` would panic trying —
/// losing the exit code behind Rust's 101.
fn report_to_stderr(message: &str) {
    use std::io::Write;
    let mut stderr = std::io::stderr();
    let _ = writeln!(stderr, "{message}");
    let _ = stderr.flush();
}

fn main() {
    // An abandoned read-only tool call may still be finishing on a
    // blocking thread; dropping the runtime would wait for it forever.
    // Exit directly — every committed write already synced.
    //
    // Daemon launches are prepared HERE, before the runtime exists:
    // - `--managed` runs its authorization gate and pins RUAGENT_HOME in
    //   this single-threaded environment (launchd inherits nothing);
    // - PATH repair likewise writes the process environment and must not
    //   run inside the multithreaded runtime.
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.as_slice() == ["--desktop-build-id"] {
        println!("{}", option_env!("RUAGENT_BUILD_ID").unwrap_or(""));
        return;
    }
    if raw.first().map(String::as_str) == Some("daemon") {
        let flag = raw.get(1).map(String::as_str);
        if flag == Some("--managed") {
            match ruagent::daemon_managed_preflight() {
                Ok(ruagent::ManagedEntry::Authorized) => {}
                Ok(ruagent::ManagedEntry::Declined) => std::process::exit(0),
                Err(error) => {
                    eprintln!("application error: {error}");
                    std::process::exit(1);
                }
            }
        }
        if flag != Some("--install-agent") {
            // launchd provides no login-shell PATH; the desktop's repair is
            // the existing precedent (plan §9.1). Failure refuses startup —
            // and never writes into the DEFAULT data directory: the error
            // goes to stderr (launchd's log) plus, for the managed entry,
            // the fixed last-error file the shell reads.
            if let Err(error) = fix_path_env::fix() {
                ruagent::daemon_path_repair_failed(&error.to_string(), flag == Some("--managed"));
                eprintln!("application error: daemon startup failed: PATH repair: {error}");
                std::process::exit(1);
            }
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let code = match runtime.block_on(ruagent::run()) {
        Ok(()) => 0,
        Err(error) => {
            // stderr may itself be the broken terminal (a hangup IS
            // the common path here): `eprintln!` panics on write
            // failure, which would bury the exit code 1 behind a
            // 101 — write directly and ignore the error instead.
            report_to_stderr(&format!("application error: {}", error));
            1
        }
    };
    std::process::exit(code);
}

//! `ruagent app-server`: the kernel protocol for the desktop client (plan
//! §5). Newline-delimited JSON-RPC 2.0 over stdio; one process can host
//! several sessions, each through its own `SessionHost`.

pub(crate) mod connection;
#[cfg(test)]
mod context_pressure_tests;
#[cfg(test)]
mod context_projection_tests;
pub(crate) mod convert;
pub(crate) mod dream_runner;
pub(crate) mod handlers;
#[cfg(test)]
mod read_path_tests;
#[cfg(test)]
mod rpc_harness;
pub(crate) mod server;
#[cfg(test)]
mod session_time_e2e_tests;
#[cfg(test)]
mod session_window_tests;
pub(crate) mod stdio;
pub(crate) mod wire;
#[cfg(test)]
mod worker_activity_tests;
#[cfg(test)]
pub(crate) mod worker_phase_fixture_tests;
#[cfg(test)]
mod worker_row_fixture_tests;
#[cfg(test)]
mod worker_run_ga_tests;
#[cfg(test)]
mod worker_window_tests;

use std::io;
use std::path::Path;
use std::sync::Arc;

const USAGE: &str = "usage: ruagent app-server --listen stdio | ruagent app-server generate-ts --out <dir> [--shell-out <file>]";

/// `args` are the words after `app-server`. Runs before project discovery:
/// the server is not bound to the process working directory.
pub(crate) async fn run(args: &[String]) -> io::Result<()> {
    match args {
        [listen, transport] if listen == "--listen" && transport == "stdio" => serve_stdio().await,
        [command, out, dir] if command == "generate-ts" && out == "--out" => {
            crate::protocol::export_ts::generate(Path::new(dir), None)
        }
        [command, out, dir, shell_out, file]
            if command == "generate-ts" && out == "--out" && shell_out == "--shell-out" =>
        {
            crate::protocol::export_ts::generate(Path::new(dir), Some(Path::new(file)))
        }
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
    }
}

/// stdout carries only protocol messages; diagnostics go to stderr.
async fn serve_stdio() -> io::Result<()> {
    let paths = crate::project::RuagentPaths::discover()?;
    let server = Arc::new(server::Server::new(paths));
    // One-time last-message backfill, in the background (see the daemon).
    {
        let index_server = server.clone();
        tokio::spawn(async move {
            if let Err(error) = index_server
                .run_message_index(|line| eprintln!("[app-server] {line}"))
                .await
            {
                eprintln!("[app-server] last-message backfill failed: {error}");
            }
        });
    }
    let frames = stdio::spawn_reader()?;
    let (outbound, writer) = stdio::spawn_writer()?;
    eprintln!(
        "[app-server] protocol {} listening on stdio (pid {})",
        crate::protocol::PROTOCOL_VERSION,
        std::process::id()
    );
    let connection = connection::Connection::new(server, connection::Transport::Stdio, outbound);
    let failures = connection::serve_conn(connection, frames).await;
    let written = writer
        .join()
        .map_err(|_| io::Error::other("stdout writer thread panicked"))?;
    if let Err(error) = written {
        eprintln!("[app-server] stdout closed early: {error}");
    }
    if !failures.is_empty() {
        return Err(io::Error::other(failures.join("; ")));
    }
    eprintln!("[app-server] stdin closed; all sessions closed");
    Ok(())
}

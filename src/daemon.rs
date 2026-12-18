//! `ruagent daemon`: the long-lived user-level host of sessions (plan §3,
//! §9). Local clients reach it over a Unix socket (NDJSON, same framing as
//! stdio); remote devices reach it over a loopback HTTP `/ruagent`
//! WebSocket, only reachable through Tailscale Serve and only when enabled.

pub(crate) mod client;
pub(crate) mod managed;
pub(crate) mod serve;
mod state;

pub(crate) use serve::run;
pub(crate) use state::{Daemon, PersistOutcome, RemoteConfig};

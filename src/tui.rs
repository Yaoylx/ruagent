pub(crate) mod composer;
mod context_map;
pub(crate) mod editor;
mod hitmap;
mod host;
mod input;
pub(crate) mod markdown;
mod mouse;
mod overlay;
pub(crate) mod remote;
mod render;
mod run;
mod sidebar;
mod state;
pub(crate) mod terminal;
pub(crate) mod theme;
pub(crate) mod transcript;
mod update;

pub(crate) use crate::daemon::client::{daemon_reachable, daemon_socket};
pub(crate) use host::TuiHost;
pub(crate) use host::rpc_result;
pub(crate) use remote::{RemoteHost, RemoteSession};
pub(crate) use run::run;
pub(crate) use terminal::available;

/// Terminal-local preferences carried from `[tui]` into the UI: theme
/// and mouse are properties of this machine's terminal, so client mode
/// reads them from the local configuration too (plan §6.3).
#[derive(Clone, Copy, Debug)]
pub(crate) struct TuiOptions {
    pub theme: crate::config::ThemeChoice,
    pub mouse: bool,
}

impl Default for TuiOptions {
    fn default() -> Self {
        Self {
            theme: crate::config::ThemeChoice::Auto,
            mouse: true,
        }
    }
}

impl From<&crate::config::TuiConfig> for TuiOptions {
    fn from(config: &crate::config::TuiConfig) -> Self {
        Self {
            theme: config.theme,
            mouse: config.mouse,
        }
    }
}

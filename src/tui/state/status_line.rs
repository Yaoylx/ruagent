//! The status line ownership group: the transient status toast, the
//! context meter and the model identity the bottom row displays.

/// The status line group of `Ui` — the bottom row's display facts.
pub(in crate::tui) struct StatusLine {
    pub(in crate::tui) status: String,
    pub(in crate::tui) context_status_line: String,
    pub(in crate::tui) memory_notifications: std::collections::BTreeSet<String>,
    pub(in crate::tui) current_model: String,
    pub(in crate::tui) current_model_name: String,
    /// The occupancy zone string the last ContextStatus carried — the
    /// status bar colors by it (plan §5.3.6 item 4).
    pub(in crate::tui) context_zone: Option<String>,
    /// Context occupancy fraction (0..=1) for the status meter;
    /// independent of the formatted status line.
    pub(in crate::tui) context_occupancy: Option<f64>,
    /// The second count the status row last painted — a redraw happens
    /// when THIS integer changes, not on any frame's wall clock.
    /// Cell because render_status borrows &self while painting.
    pub(in crate::tui) shown_secs: std::cell::Cell<u64>,
}

impl StatusLine {
    pub(crate) fn new() -> Self {
        Self {
            status: String::new(),
            context_status_line: String::new(),
            memory_notifications: Default::default(),
            current_model: String::new(),
            current_model_name: String::new(),
            context_zone: None,
            context_occupancy: None,
            shown_secs: std::cell::Cell::new(u64::MAX),
        }
    }
}

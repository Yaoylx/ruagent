//! The modal ownership group: at most one modal dialog is open at a
//! time — the model selector, the effort selector, or the armed
//! confirmation of a model switch. A single enum makes their mutual
//! exclusion a type fact instead of a pair of independent `Option`s.

/// An armed confirmation bound to one target: counts the daemon asked
/// to confirm for THAT provider/model — picking another option, opening
/// another selector, or cancelling drops it.
#[derive(Clone)]
pub(in crate::tui) struct ConfirmArm {
    pub provider_id: String,
    pub model_id: String,
    pub impact: crate::model::SwitchImpact,
}

#[derive(Clone)]
pub(in crate::tui) struct ModelSelectionState {
    pub options: Vec<crate::config::ModelOption>,
    pub selected_index: usize,
}

#[derive(Clone)]
pub(in crate::tui) struct EffortSelectionState {
    pub options: Vec<Option<String>>,
    pub selected_index: usize,
    pub current_effort: Option<String>,
    pub default_effort: Option<String>,
}

impl EffortSelectionState {
    pub(in crate::tui) fn label(&self, index: usize) -> String {
        let effort = &self.options[index];
        let mut label = effort
            .as_deref()
            .unwrap_or("Unspecified (provider default)")
            .to_owned();
        if effort.is_some() && effort == &self.default_effort {
            label.push_str(" (configured default)");
        }
        if effort == &self.current_effort {
            label.push_str(" (current)");
        }
        label
    }
}

/// The one modal layer above the working surface. `Confirm` carries
/// the selector state of the model selection it was armed in — the
/// arm names exactly one provider/model and dies with any movement,
/// cancel or replacement.
#[derive(Clone)]
pub(in crate::tui) enum Modal {
    ModelSelection(ModelSelectionState),
    EffortSelection(EffortSelectionState),
    Confirm(ModelSelectionState, ConfirmArm),
}

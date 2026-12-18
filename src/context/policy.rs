use super::state::ContextState;
use super::{ContextError, ContextRole, MessageId, Origin};
use std::collections::HashMap;

/// The display and the compressor use the same one hard protection: the
/// latest real user message can never enter a compressed range.
pub(crate) fn protection_reasons(
    state: &ContextState,
) -> Result<HashMap<MessageId, Vec<String>>, ContextError> {
    state.validate_structure()?;
    let mut protected = HashMap::<MessageId, Vec<String>>::new();
    let real_user = |message: &&super::ContextMessage| {
        message.origin == Origin::UserInput
            || (message.origin == Origin::Legacy && message.role == ContextRole::User)
    };
    if let Some(latest_user_message) = state.messages().iter().rev().find(real_user) {
        protected.insert(latest_user_message.id, vec!["latest_real_user".into()]);
    }
    Ok(protected)
}

use super::{ContextError, MessageId};
use serde::{Deserialize, Serialize};

use std::collections::HashMap;
use std::fmt;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MessageRef(u64);

impl MessageRef {
    pub(crate) fn parse(value: &str) -> Result<Self, ContextError> {
        let digits = value.strip_prefix('m').ok_or_else(|| {
            ContextError::InvalidMessage(format!(
                "invalid message ref '{}': expected prefix 'm'",
                value
            ))
        })?;
        if digits.len() < 5 {
            return Err(ContextError::InvalidMessage(format!(
                "invalid message ref `{}`: expected decimal digits",
                value
            )));
        }

        if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(ContextError::InvalidMessage(format!(
                "invalid message ref `{}`: expected decimal digits",
                value
            )));
        }
        let sequence = digits.parse::<u64>().map_err(|error| {
            ContextError::InvalidMessage(format!("invalid message ref `{}`: {}", value, error))
        })?;
        if sequence == 0 {
            return Err(ContextError::InvalidMessage(String::from(
                "message ref sequence must be greater than zero",
            )));
        }

        let message_ref = Self(sequence);
        let canonical = message_ref.to_string();
        if value != canonical.as_str() {
            return Err(ContextError::InvalidMessage(format!(
                "invalid message ref `{}`: canonical form is `{}`",
                value, canonical
            )));
        }
        Ok(message_ref)
    }
    pub(crate) fn sequence(self) -> u64 {
        self.0
    }
}
impl fmt::Display for MessageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "m{:05}", self.0)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PersistedRefBindingV1 {
    pub(crate) message_id: MessageId,
    pub(crate) message_ref: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PersistedRefMapV1 {
    pub(crate) next_ref_sequence: u64,
    pub(crate) bindings: Vec<PersistedRefBindingV1>,
}

#[derive(Clone)]
pub(crate) struct RefMap {
    by_message_id: HashMap<MessageId, MessageRef>,
    by_message_ref: HashMap<MessageRef, MessageId>,
    next_ref_sequence: u64,
}

impl RefMap {
    pub(crate) fn new() -> Self {
        Self {
            by_message_id: HashMap::new(),
            by_message_ref: HashMap::new(),
            next_ref_sequence: 1,
        }
    }
    pub(crate) fn assign(&mut self, message_id: &MessageId) -> MessageRef {
        if let Some(message_ref) = self.by_message_id.get(message_id) {
            return *message_ref;
        }

        let message_ref = MessageRef(self.next_ref_sequence);
        self.next_ref_sequence += 1;
        self.by_message_id.insert(*message_id, message_ref);
        self.by_message_ref.insert(message_ref, *message_id);
        message_ref
    }
    pub(crate) fn ref_for(&self, message_id: &MessageId) -> Option<MessageRef> {
        self.by_message_id.get(message_id).copied()
    }
    pub(crate) fn message_id_for(&self, message_ref: &MessageRef) -> Option<MessageId> {
        self.by_message_ref.get(message_ref).copied()
    }
    pub(crate) fn to_persisted_v1(&self) -> PersistedRefMapV1 {
        let mut bindings = self
            .by_message_id
            .iter()
            .map(|(message_id, message_ref)| {
                (
                    message_ref.sequence(),
                    PersistedRefBindingV1 {
                        message_id: *message_id,
                        message_ref: message_ref.to_string(),
                    },
                )
            })
            .collect::<Vec<_>>();
        bindings.sort_by_key(|(sequence, _)| *sequence);
        PersistedRefMapV1 {
            next_ref_sequence: self.next_ref_sequence,
            bindings: bindings.into_iter().map(|(_, binding)| binding).collect(),
        }
    }
    pub(crate) fn from_persisted_v1(persisted: PersistedRefMapV1) -> Result<Self, ContextError> {
        let mut refs = Self {
            by_message_id: HashMap::new(),
            by_message_ref: HashMap::new(),
            next_ref_sequence: persisted.next_ref_sequence,
        };
        for binding in persisted.bindings {
            let message_ref = MessageRef::parse(&binding.message_ref)?;
            if refs
                .by_message_id
                .insert(binding.message_id, message_ref)
                .is_some()
            {
                return Err(ContextError::InvalidMessage(format!(
                    "duplicate persisted message id {:?}",
                    binding.message_id
                )));
            }
            if refs
                .by_message_ref
                .insert(message_ref, binding.message_id)
                .is_some()
            {
                return Err(ContextError::InvalidMessage(format!(
                    "duplicate persisted message ref `{}`",
                    message_ref
                )));
            }
        }
        Ok(refs)
    }
    pub(crate) fn binding_count(&self) -> usize {
        self.by_message_id.len()
    }
    /// The ref the next assigned message will receive: deterministic
    /// while nothing else is appended, which the atomic memory commit's
    /// loaded-hash check guarantees.
    pub(crate) fn next_ref_sequence_preview(&self) -> u64 {
        self.next_ref_sequence
    }

    pub(crate) fn validate_next_sequence(&self) -> Result<(), ContextError> {
        let mut assigned_refs = self.by_message_ref.keys().copied().collect::<Vec<_>>();
        assigned_refs.sort_by_key(|message_ref| message_ref.sequence());
        let mut expected_sequence = 1_u64;
        for message_ref in assigned_refs {
            if message_ref.sequence() != expected_sequence {
                return Err(ContextError::InvalidMessage(format!(
                    "non-sequential message ref `{}`: expected `{}`",
                    message_ref,
                    MessageRef(expected_sequence)
                )));
            }
            expected_sequence = expected_sequence.checked_add(1).ok_or_else(|| {
                ContextError::InvalidMessage(String::from("next ref sequence overflow"))
            })?;
        }

        if self.next_ref_sequence != expected_sequence {
            return Err(ContextError::InvalidMessage(format!(
                "invalid next ref sequence {}: expected {}",
                self.next_ref_sequence, expected_sequence
            )));
        }
        Ok(())
    }
}

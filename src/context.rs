pub(crate) mod budget;
pub(crate) mod cache;
pub(crate) mod clock;
pub(crate) mod content;
pub(crate) mod exchange;
pub(crate) mod identity;
mod intent;
pub(crate) mod journal;
#[cfg(test)]
mod journal_tests;
pub(crate) mod last_message;
pub(crate) mod map;
pub(crate) mod memory_prefix;
mod message;
pub(crate) mod query;
pub(crate) mod query_service;
pub(crate) mod report;
pub(crate) mod request_budget;
pub(crate) mod result_view;
#[cfg(test)]
mod result_view_tests;
pub(crate) mod transaction;
pub(crate) mod working_state;

pub(crate) use message::{
    CanonicalBlock, ContextMessage, ContextProvenance, ContextRole, MessageId, Origin,
};
mod compress;
mod refs;
mod state;
pub(crate) use compress::CompressionBlock;
pub(crate) use journal::SaveFailure;
pub(crate) use state::ContextState;
use std::fmt;
mod policy;
mod project;
pub(crate) use project::PreparedContext;
#[cfg(test)]
mod compress_tests;
#[cfg(test)]
mod history_fixture_tests;
#[cfg(test)]
mod history_source_tests;
pub(crate) mod projection_view;
#[cfg(test)]
mod projection_view_tests;
pub(crate) mod runtime;
#[cfg(test)]
mod task_record_tests;
#[cfg(test)]
mod working_state_tests;
#[cfg(test)]
mod working_state_tool_tests;
pub(crate) use runtime::{ContextRuntime, ContextStatusSummary, SharedContext, shared_context};
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ContextError {
    InvalidMessage(String),
    /// Argument/span validation of compress ranges: the model's input was
    /// rejected. Distinct from internal invalid-state errors so the tool
    /// boundary can map exactly this kind to InvalidArguments.
    InvalidRange(String),
    Serialization(String),
    Persistence(String),
    UnsupportedVersion(u32),
}

impl fmt::Display for ContextError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ContextError::InvalidMessage(message) => {
                write!(formatter, "invalid context message: {}", message)
            }
            ContextError::InvalidRange(message) => {
                write!(formatter, "invalid compression range: {}", message)
            }
            ContextError::Serialization(message) => {
                write!(formatter, "context serialization failed: {}", message)
            }
            ContextError::Persistence(message) => {
                write!(formatter, "context persistence failed: {}", message)
            }
            ContextError::UnsupportedVersion(version) => {
                write!(formatter, "unsupported context schema version: {}", version)
            }
        }
    }
}

impl std::error::Error for ContextError {}

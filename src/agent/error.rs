use crate::model::ModelError;
use std::fmt;
#[derive(Debug)]
pub(crate) enum AgentError {
    Model(ModelError),
    StepLimitExceeded,
    StoppedByUser,
}
impl fmt::Display for AgentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AgentError::Model(error) => {
                write!(formatter, "{}", error)
            }
            AgentError::StepLimitExceeded => {
                write!(formatter, "agent step limit exceeded")
            }
            AgentError::StoppedByUser => {
                write!(formatter, "turn stopped by user")
            }
        }
    }
}
impl std::error::Error for AgentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            AgentError::Model(error) => Some(error),
            AgentError::StepLimitExceeded | AgentError::StoppedByUser => None,
        }
    }
}
impl From<ModelError> for AgentError {
    fn from(error: ModelError) -> Self {
        AgentError::Model(error)
    }
}

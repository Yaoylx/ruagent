use std::fmt;
#[derive(Debug)]
pub(crate) enum ModelError {
    EmptyHistory,
    EmptyInput,
    UnexpectedMessage,
    Serialization(String),
    Http(String),
    Configuration(String),
    Persistence(String),
    /// A stop was accepted while the request was being prepared or before
    /// its nth attempt was authorized: no attempt record and no HTTP
    /// request exist for it. `detail` names where the stop landed.
    Stopped(String),
    Response {
        message: String,
        diagnostic: Box<crate::model::ResponseDiagnostic>,
    },
}
impl ModelError {
    /// The diagnostic keeps only typed usage, in `usage` and in the two body
    /// positions providers report it (`usage`, `response.usage`); the rest of
    /// the body is kept as received.
    pub(crate) fn response(
        message: impl Into<String>,
        mut body: serde_json::Value,
        mut usage: Option<crate::model::ModelUsage>,
    ) -> Self {
        for pointer in ["/usage", "/response/usage"] {
            if let Some(raw) = body.pointer_mut(pointer) {
                *raw = crate::model::typed_usage(raw);
            }
        }
        if let Some(raw) = usage.as_mut().and_then(|usage| usage.raw_usage.as_mut()) {
            *raw = crate::model::typed_usage(raw);
        }
        Self::Response {
            message: message.into(),
            diagnostic: Box::new(crate::model::ResponseDiagnostic {
                body,
                usage,
                origin: None,
            }),
        }
    }

    /// `response`, with the stream failure origin the PARSER assigned at
    /// its local branch — the only way a diagnostic may claim to be a
    /// truncation or a verified error envelope.
    pub(crate) fn response_with_origin(
        message: impl Into<String>,
        body: serde_json::Value,
        usage: Option<crate::model::ModelUsage>,
        origin: crate::model::StreamErrorOrigin,
    ) -> Self {
        let mut error = Self::response(message, body, usage);
        if let Self::Response { diagnostic, .. } = &mut error {
            diagnostic.origin = Some(origin);
        }
        error
    }

    pub(crate) fn diagnostic(&self) -> Option<&crate::model::ResponseDiagnostic> {
        match self {
            Self::Response { diagnostic, .. } => Some(diagnostic),
            _ => None,
        }
    }

    /// Whether the request ended because a stop was accepted, not because
    /// the provider or the context failed.
    pub(crate) fn is_stopped(&self) -> bool {
        matches!(self, Self::Stopped(_))
    }

    pub(crate) fn stopped(detail: impl Into<String>) -> Self {
        Self::Stopped(format!("StoppedByUser: {}", detail.into()))
    }
}
/// Configuration facts surface through the model layer exactly as
/// before (M2 K8): the variant and its Display text are unchanged —
/// only the error TYPE at the parse boundary is config's own.
impl From<crate::config::ConfigError> for ModelError {
    fn from(error: crate::config::ConfigError) -> Self {
        ModelError::Configuration(error.0)
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ModelError::EmptyHistory => {
                write!(formatter, "the history is empty")
            }
            ModelError::EmptyInput => {
                write!(formatter, "the input is empty")
            }
            ModelError::UnexpectedMessage => {
                write!(formatter, "the model received an unexpected message")
            }
            ModelError::Serialization(message) => {
                write!(formatter, "{}", message)
            }
            ModelError::Http(message) => {
                write!(formatter, "{}", message)
            }
            ModelError::Configuration(message) => {
                write!(formatter, "{}", message)
            }
            ModelError::Persistence(message) => {
                write!(formatter, "{}", message)
            }
            ModelError::Stopped(message) => {
                write!(formatter, "{}", message)
            }
            ModelError::Response { message, .. } => write!(formatter, "{}", message),
        }
    }
}

impl std::error::Error for ModelError {}

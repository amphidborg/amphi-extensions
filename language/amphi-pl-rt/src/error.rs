//! A failure the interpreter can catch, or one it must not.
//!
//! Why: `throw "x"` is an ordinary error (`P0001`). Cancel and the step limit are not:
//! `finally` does not run for them (decisions §3.3).

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtError {
    pub message: String,
    pub sqlstate: &'static str,
    pub retryable: bool,
    pub catchable: bool,
    pub cause: Option<Box<RtError>>,
}

impl RtError {
    pub fn user(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            sqlstate: "P0001",
            retryable: false,
            catchable: true,
            cause: None,
        }
    }

    pub fn cancelled() -> Self {
        Self {
            message: "cancelled".to_owned(),
            sqlstate: "57014",
            retryable: false,
            catchable: false,
            cause: None,
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            sqlstate: "XX000",
            retryable: false,
            catchable: false,
            cause: None,
        }
    }

    pub fn sql(sqlstate: &'static str, message: impl Into<String>, catchable: bool) -> Self {
        Self {
            message: message.into(),
            sqlstate,
            retryable: sqlstate.starts_with("40"),
            catchable,
            cause: None,
        }
    }

    pub fn with_cause(mut self, cause: RtError) -> Self {
        self.cause = Some(Box::new(cause));
        self
    }
}

impl fmt::Display for RtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RtError {}

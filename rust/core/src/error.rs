//! Shared error type; variants mirror the Python exceptions the U1 modules raise.
use std::fmt;

#[derive(Debug)]
pub enum Error {
    Sql(rusqlite::Error),
    Json(serde_json::Error),
    Io(std::io::Error),
    /// Python `KeyError`.
    KeyNotFound(String),
    /// `states.IllegalTransition`.
    IllegalTransition(String),
    /// Python `PermissionError`.
    Permission(String),
    /// Python `ValueError`.
    Value(String),
    /// `security.PolicyViolation` (a ValueError subclass in Python).
    Policy(String),
    /// `workspace.WorkspaceError`.
    Workspace(String),
    /// `jsonschema.ValidationError`.
    Validation(String),
    /// `ollaya.OllayaUnavailable`.
    Unavailable(String),
    /// `lanes.JobCancelled` (job id).
    Cancelled(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Sql(e) => write!(f, "{e}"),
            Error::Json(e) => write!(f, "{e}"),
            Error::Io(e) => write!(f, "{e}"),
            Error::KeyNotFound(s) | Error::IllegalTransition(s) | Error::Permission(s) | Error::Value(s)
            | Error::Policy(s) | Error::Workspace(s) | Error::Validation(s) | Error::Unavailable(s) => write!(f, "{s}"),
            Error::Cancelled(j) => write!(f, "job cancelled: {j}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Sql(e)
    }
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e)
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

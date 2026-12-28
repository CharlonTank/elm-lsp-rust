//! Why a call did not do what it was asked for

use std::fmt;
use std::io;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Failure {
    /// Something the caller can act on, such as a wrong position or a file
    /// outside of any project. This is the full text that the agent is shown.
    Refused(String),
    /// Files that somebody else wrote while a change to them was computed. The
    /// call can start over with them.
    FilesChanged(String),
}

pub(crate) type Outcome<T> = Result<T, Failure>;

/// A refusal in these words
pub(crate) fn refused<T>(reason: impl Into<String>) -> Outcome<T> {
    Err(Failure::Refused(reason.into()))
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Failure::Refused(text) | Failure::FilesChanged(text)) = self;
        f.write_str(text)
    }
}

impl From<String> for Failure {
    fn from(reason: String) -> Self {
        Failure::Refused(reason)
    }
}

impl From<&str> for Failure {
    fn from(reason: &str) -> Self {
        Failure::Refused(reason.to_string())
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Failure::Refused(error.to_string())
    }
}

//! Typed errors of the engine.

use std::fmt;

#[derive(Debug)]
pub enum TernError {
    Io(std::io::Error),
    EmptyKey,
    EmptyQuery,
    CorruptSegment(String),
}

impl fmt::Display for TernError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TernError::Io(e) => write!(f, "io error: {}", e),
            TernError::EmptyKey => write!(f, "document key must not be empty"),
            TernError::EmptyQuery => write!(f, "query must contain at least one token"),
            TernError::CorruptSegment(p) => write!(f, "corrupt segment file: {}", p),
        }
    }
}

impl std::error::Error for TernError {}

impl From<std::io::Error> for TernError {
    fn from(e: std::io::Error) -> Self {
        TernError::Io(e)
    }
}

pub type TernResult<T> = Result<T, TernError>;

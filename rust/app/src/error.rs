//! Error type shared by the configuration, crypto, and store modules.
//!
//! The Go panel returns plain `error` values whose text is printed at startup
//! and never parsed. Keeping one small enum here means the later modules do not
//! grow their own error traits before they have a reason to.

use std::fmt;

/// A configuration or cryptographic failure.
#[derive(Debug)]
pub enum Error {
    /// An environment value violated a startup guard.
    Config(String),
    /// A crypto primitive could not produce its output (randomness failure).
    Crypto(String),
    /// A state-directory operation failed.
    Io(std::io::Error),
    /// A persistent state file could not be loaded or saved.
    Store(String),
}

impl Error {
    /// Builds a configuration error from a message.
    pub fn config(message: impl Into<String>) -> Self {
        Error::Config(message.into())
    }

    /// Builds a crypto error from a message.
    pub fn crypto(message: impl Into<String>) -> Self {
        Error::Crypto(message.into())
    }

    /// Builds a state-store error from a message.
    pub fn store(message: impl Into<String>) -> Self {
        Error::Store(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Config(message) | Error::Crypto(message) | Error::Store(message) => {
                f.write_str(message)
            }
            Error::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(error) => Some(error),
            Error::Config(_) | Error::Crypto(_) | Error::Store(_) => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::Io(error)
    }
}

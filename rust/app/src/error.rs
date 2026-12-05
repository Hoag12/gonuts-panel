//! Error type shared by the configuration, crypto, and store modules.
//!
//! The Go panel returns plain `error` values whose text is printed at startup
//! and never parsed, plus four package sentinels (`store.ErrNotFound`,
//! `ErrUsed`, `ErrExpired`, `ErrAttempts`) that callers compare with
//! `errors.Is`. The sentinels become unit variants here so request handlers can
//! match them directly; the remaining variants carry a message.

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
    /// The requested store entity does not exist (`store.ErrNotFound`).
    NotFound,
    /// A pairing code was already redeemed (`store.ErrUsed`).
    Used,
    /// A pairing code is past its expiry (`store.ErrExpired`).
    Expired,
    /// A pairing code exceeded its redemption attempts (`store.ErrAttempts`).
    Attempts,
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
            Error::NotFound => f.write_str("store: pairing code not found"),
            Error::Used => f.write_str("store: pairing code already used"),
            Error::Expired => f.write_str("store: pairing code expired"),
            Error::Attempts => f.write_str("store: too many pairing attempts"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(error) => Some(error),
            Error::Config(_)
            | Error::Crypto(_)
            | Error::Store(_)
            | Error::NotFound
            | Error::Used
            | Error::Expired
            | Error::Attempts => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::Io(error)
    }
}

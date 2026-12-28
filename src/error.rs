//! Error type shared by every command.
//!
//! One enum rather than a hierarchy: the variant names the failure class the
//! CLI reports (and the `type` field of the `--json` error envelope).

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// Bad or missing configuration / roster state.
    Config(String),
    /// A credential could not be read.
    CredentialRead(String),
    /// A credential could not be written.
    CredentialWrite(String),
    /// The requested account is not managed.
    AccountNotFound(String),
    /// A switch could not be completed.
    Switch(String),
    /// User input failed validation.
    Validation(String),
    /// cswap's own lock could not be taken.
    Lock(String),
    /// Claude Code's own lock stayed held.
    ClaudeLockTimeout(String),
    /// Session-mode (`cswap run`) failure.
    Session(String),
    /// Export / import failure.
    Transfer(String),
    /// Legacy data directory migration failure.
    Migration(String),
    Io(std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Stable machine-readable name, used in the JSON error envelope.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::Config(_) => "ConfigError",
            Error::CredentialRead(_) => "CredentialReadError",
            Error::CredentialWrite(_) => "CredentialWriteError",
            Error::AccountNotFound(_) => "AccountNotFoundError",
            Error::Switch(_) => "SwitchError",
            Error::Validation(_) => "ValidationError",
            Error::Lock(_) => "LockError",
            Error::ClaudeLockTimeout(_) => "ClaudeCodeLockTimeout",
            Error::Session(_) => "SessionError",
            Error::Transfer(_) => "TransferError",
            Error::Migration(_) => "MigrationError",
            Error::Io(_) => "OSError",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Error::Config(m)
            | Error::CredentialRead(m)
            | Error::CredentialWrite(m)
            | Error::AccountNotFound(m)
            | Error::Switch(m)
            | Error::Validation(m)
            | Error::Lock(m)
            | Error::ClaudeLockTimeout(m)
            | Error::Session(m)
            | Error::Transfer(m)
            | Error::Migration(m) => m.clone(),
            Error::Io(e) => e.to_string(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

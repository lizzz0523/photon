use std::path::PathBuf;

use thiserror::Error;

pub type Result<T> = std::result::Result<T, PhotonError>;

#[derive(Debug, Error)]
pub enum PhotonError {
    #[error("invalid game id '{0}': must be 1..=64 chars of [a-z0-9._-], not start with '.', and not contain '..'")]
    InvalidGameId(String),

    #[error("invalid engine id '{0}': must be 1..=64 chars of [a-z0-9._-], not start with '.', and not contain '..'")]
    InvalidEngineId(String),

    #[error("{kind} engine not found: {id}")]
    EngineNotFound { kind: String, id: String },

    #[error("{kind} engine already exists: {id}")]
    EngineAlreadyExists { kind: String, id: String },

    #[error("incompatible engine: {0}")]
    IncompatibleEngine(String),

    #[error("prefix not found: {0}")]
    PrefixNotFound(String),

    #[error("unsupported recipe schema_version: expected {expected}, got {actual}")]
    UnsupportedSchemaVersion { expected: u32, actual: u32 },

    #[error("invalid recipe: {0}")]
    InvalidRecipe(String),

    #[error("could not resolve home directory (set PHOTON_HOME or HOME)")]
    MissingHomeDir,

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("command failed ({cmd}): {details}")]
    CommandFailed { cmd: String, details: String },

    #[error("command not yet implemented: {0}")]
    NotImplemented(&'static str),
}

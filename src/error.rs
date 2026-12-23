use std::path::PathBuf;

use thiserror::Error;

pub type Result<T> = std::result::Result<T, PhotonError>;

#[derive(Debug, Error)]
pub enum PhotonError {
    #[error("invalid game id '{0}': must be 1..=64 chars of [a-z0-9._-], not start with '.' or '-', and not contain '..'")]
    InvalidGameId(String),

    #[error("invalid engine id '{0}': must be 1..=64 chars of [a-z0-9._-], not start with '.' or '-', and not contain '..'")]
    InvalidEngineId(String),

    #[error("{kind} engine not found: {id}")]
    EngineNotFound { kind: String, id: String },

    #[error("{kind} engine already exists: {id}")]
    EngineAlreadyExists { kind: String, id: String },

    #[error("incompatible engine: {0}")]
    IncompatibleEngine(String),

    #[error("prefix not found: {0}")]
    PrefixNotFound(String),

    #[error("invalid snapshot id '{0}': must be 1..=64 chars of [a-z0-9._-], not start with '.' or '-', and not contain '..'")]
    InvalidSnapshotId(String),

    #[error("snapshot not found: {game_id}/{snapshot_id}")]
    SnapshotNotFound {
        game_id: String,
        snapshot_id: String,
    },

    #[error("snapshot already exists: {game_id}/{snapshot_id}")]
    SnapshotAlreadyExists {
        game_id: String,
        snapshot_id: String,
    },

    #[error("checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },

    #[error("download failed ({url}): {details}")]
    DownloadFailed { url: String, details: String },

    #[error("{kind} engine '{id}' is in use by prefix(es): {}", prefixes.join(", "))]
    EngineInUse {
        kind: String,
        id: String,
        prefixes: Vec<String>,
    },

    #[error("catalog entry not found for {kind} engine '{id}'")]
    CatalogEntryNotFound { kind: String, id: String },

    #[error("unsupported recipe schema_version: expected {expected}, got {actual}")]
    UnsupportedSchemaVersion { expected: u32, actual: u32 },

    #[error("invalid recipe: {0}")]
    InvalidRecipe(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("invalid engine bundle: {0}")]
    InvalidEngineBundle(String),

    #[error("unsafe path rejected: {0}")]
    UnsafePath(String),

    #[error("prefix mismatch: {0}")]
    PrefixMismatch(String),

    #[error("base prefix for wine '{wine_id}' is not initialized; run `photon init <recipe>` first")]
    BasePrefixNotReady { wine_id: String },

    #[error("corrupt or missing manifest: {0}")]
    CorruptManifest(String),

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

    #[error("{details}")]
    ExitStatus { code: i32, details: String },
}

impl PhotonError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::ExitStatus { code, .. } => (*code).clamp(1, 255) as u8,
            _ => 1,
        }
    }
}

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("invalid manifest: {0}")]
    InvalidManifest(String),

    #[error("invalid snapshot path: {0}")]
    InvalidPath(String),

    #[error("hash mismatch for {what}: expected {expected}, got {actual}")]
    HashMismatch {
        what: String,
        expected: String,
        actual: String,
    },

    #[error("block not found: {0}")]
    BlockNotFound(String),

    #[error("snapshot not found: {0}")]
    SnapshotNotFound(String),

    #[error("block data is corrupt: {0}")]
    CorruptBlock(String),

    #[error("snapshot {snapshot} already exists")]
    SnapshotExists { snapshot: String },

    #[error("repository is busy: {0}")]
    Lock(String),

    #[error("unsupported operation: {0}")]
    Unsupported(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("path escapes the restore target: {0}")]
    UnsafePath(PathBuf),
}

pub type Result<T> = std::result::Result<T, Error>;

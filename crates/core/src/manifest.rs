//! Snapshot manifest format (format version 1).
//!
//! A manifest describes the complete logical file tree of one restore point.
//! Physical content blocks are referenced by hash and may be shared between
//! snapshots. Manifests never reference other manifests, so every snapshot is
//! independently restorable.

use std::collections::{HashMap, HashSet};

use chrono::DateTime;
use serde::{Deserialize, Serialize};

use crate::chunk::MAX_CHUNK_SIZE;
use crate::hash::{is_valid_hash, validate_hash};
use crate::Error;

pub const FORMAT_VERSION: u32 = 1;
pub const MAX_PATH_LEN: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotStatus {
    /// Every requested source entry was captured.
    Complete,
    /// Some files or sources could not be captured; see the run report.
    Partial,
}

impl SnapshotStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            SnapshotStatus::Complete => "complete",
            SnapshotStatus::Partial => "partial",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockRef {
    /// SHA-256 hex of the uncompressed block content.
    pub hash: String,
    /// Uncompressed size in bytes.
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    File {
        /// Snapshot-relative path, always using `/` separators.
        path: String,
        size: u64,
        /// SHA-256 hex of the complete file content.
        content_hash: String,
        blocks: Vec<BlockRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mtime: Option<i64>,
    },
    Dir {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mtime: Option<i64>,
    },
    Symlink {
        path: String,
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mtime: Option<i64>,
    },
    /// Raw whole-disk or partition-device image captured as content-addressed
    /// blocks. Restored through the disk restore path in Live Recovery.
    DiskImage {
        path: String,
        /// Original device or source path the image was captured from.
        device: String,
        size: u64,
        content_hash: String,
        blocks: Vec<BlockRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sector_size: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        serial: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        partitions: Vec<PartitionRef>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartitionRef {
    pub name: String,
    pub start_sector: u64,
    pub sector_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u32>,
}

impl Entry {
    pub fn path(&self) -> &str {
        match self {
            Entry::File { path, .. }
            | Entry::Dir { path, .. }
            | Entry::Symlink { path, .. }
            | Entry::DiskImage { path, .. } => path,
        }
    }

    pub fn is_dir(&self) -> bool {
        matches!(self, Entry::Dir { .. })
    }

    pub fn is_file(&self) -> bool {
        matches!(self, Entry::File { .. })
    }

    pub fn is_disk_image(&self) -> bool {
        matches!(self, Entry::DiskImage { .. })
    }
}

/// A manifest as proposed by an agent, before the server assigns the snapshot
/// ID and authoritative commit timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestDraft {
    pub format_version: u32,
    pub agent_id: String,
    pub job: String,
    pub status: SnapshotStatus,
    pub entries: Vec<Entry>,
}

/// A committed, immutable snapshot manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format_version: u32,
    pub snapshot_id: String,
    pub agent_id: String,
    pub job: String,
    /// RFC 3339 UTC timestamp assigned by the server at commit time.
    pub created_at: String,
    pub status: SnapshotStatus,
    pub entries: Vec<Entry>,
}

/// Compact snapshot description returned by the server listing endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotSummary {
    pub snapshot_id: String,
    pub agent_id: String,
    pub job: String,
    pub created_at: String,
    pub status: SnapshotStatus,
    pub file_count: u64,
    pub directory_count: u64,
    pub symlink_count: u64,
    #[serde(default)]
    pub disk_image_count: u64,
    pub total_bytes: u64,
}

impl Manifest {
    pub fn from_draft(draft: ManifestDraft, snapshot_id: String, created_at: String) -> Self {
        Manifest {
            format_version: draft.format_version,
            snapshot_id,
            agent_id: draft.agent_id,
            job: draft.job,
            created_at,
            status: draft.status,
            entries: draft.entries,
        }
    }

    pub fn summary(&self) -> SnapshotSummary {
        let mut file_count = 0;
        let mut directory_count = 0;
        let mut symlink_count = 0;
        let mut disk_image_count = 0;
        let mut total_bytes = 0;
        for entry in &self.entries {
            match entry {
                Entry::File { size, .. } => {
                    file_count += 1;
                    total_bytes += *size;
                }
                Entry::Dir { .. } => directory_count += 1,
                Entry::Symlink { .. } => symlink_count += 1,
                Entry::DiskImage { size, .. } => {
                    disk_image_count += 1;
                    total_bytes += *size;
                }
            }
        }
        SnapshotSummary {
            snapshot_id: self.snapshot_id.clone(),
            agent_id: self.agent_id.clone(),
            job: self.job.clone(),
            created_at: self.created_at.clone(),
            status: self.status,
            file_count,
            directory_count,
            symlink_count,
            disk_image_count,
            total_bytes,
        }
    }

    /// All distinct block hashes referenced by this manifest.
    pub fn block_hashes(&self) -> HashSet<String> {
        let mut set = HashSet::new();
        for entry in &self.entries {
            let blocks = match entry {
                Entry::File { blocks, .. } | Entry::DiskImage { blocks, .. } => Some(blocks),
                _ => None,
            };
            if let Some(blocks) = blocks {
                for block in blocks {
                    set.insert(block.hash.clone());
                }
            }
        }
        set
    }

    pub fn contains_block(&self, hash: &str) -> bool {
        self.entries.iter().any(|entry| match entry {
            Entry::File { blocks, .. } | Entry::DiskImage { blocks, .. } => {
                blocks.iter().any(|b| b.hash == hash)
            }
            _ => false,
        })
    }

    pub fn find(&self, path: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.path() == path)
    }

    pub fn validate(&self) -> crate::Result<()> {
        self.validate_common()
    }

    pub(crate) fn validate_common(&self) -> crate::Result<()> {
        if self.format_version != FORMAT_VERSION {
            return Err(Error::InvalidManifest(format!(
                "unsupported format version {} (expected {FORMAT_VERSION})",
                self.format_version
            )));
        }
        validate_identifier("snapshot_id", &self.snapshot_id)?;
        validate_agent_id(&self.agent_id)?;
        validate_job_name(&self.job)?;
        if DateTime::parse_from_rfc3339(&self.created_at).is_err() {
            return Err(Error::InvalidManifest(format!(
                "created_at is not a valid RFC 3339 timestamp: {:?}",
                self.created_at
            )));
        }
        let mut by_path: HashMap<&str, bool> = HashMap::new();
        for entry in &self.entries {
            let path = entry.path();
            validate_snapshot_path(path)?;
            if by_path.insert(path, entry.is_dir()).is_some() {
                return Err(Error::InvalidManifest(format!(
                    "duplicate entry path: {path}"
                )));
            }
            match entry {
                Entry::File {
                    size,
                    content_hash,
                    blocks,
                    ..
                } => {
                    validate_hash(content_hash)?;
                    let mut total = 0u64;
                    for block in blocks {
                        validate_hash(&block.hash)?;
                        if block.size == 0 {
                            return Err(Error::InvalidManifest(format!(
                                "zero-sized block in {path}"
                            )));
                        }
                        if block.size > MAX_CHUNK_SIZE as u64 {
                            return Err(Error::InvalidManifest(format!(
                                "block in {path} exceeds maximum chunk size"
                            )));
                        }
                        total = total.checked_add(block.size).ok_or_else(|| {
                            Error::InvalidManifest(format!("size overflow in {path}"))
                        })?;
                    }
                    if total != *size {
                        return Err(Error::InvalidManifest(format!(
                            "block sizes ({total}) do not sum to file size ({size}) in {path}"
                        )));
                    }
                }
                Entry::DiskImage {
                    device,
                    size,
                    content_hash,
                    blocks,
                    sector_size,
                    partitions,
                    ..
                } => {
                    validate_hash(content_hash)?;
                    if device.is_empty() || device.contains('\0') {
                        return Err(Error::InvalidManifest(format!(
                            "invalid disk source in {path}"
                        )));
                    }
                    let mut total = 0u64;
                    for block in blocks {
                        validate_hash(&block.hash)?;
                        if block.size == 0 {
                            return Err(Error::InvalidManifest(format!(
                                "zero-sized block in disk image {path}"
                            )));
                        }
                        if block.size > MAX_CHUNK_SIZE as u64 {
                            return Err(Error::InvalidManifest(format!(
                                "block in disk image {path} exceeds maximum chunk size"
                            )));
                        }
                        total = total.checked_add(block.size).ok_or_else(|| {
                            Error::InvalidManifest(format!("size overflow in disk image {path}"))
                        })?;
                    }
                    if total != *size {
                        return Err(Error::InvalidManifest(format!(
                            "block sizes ({total}) do not sum to disk image size ({size}) in {path}"
                        )));
                    }
                    if let Some(ss) = sector_size {
                        if *ss == 0 || !ss.is_power_of_two() {
                            return Err(Error::InvalidManifest(format!(
                                "invalid sector size in disk image {path}"
                            )));
                        }
                    }
                    let mut names = HashSet::new();
                    for part in partitions {
                        validate_snapshot_path(&format!("parts/{}", part.name))?;
                        if !names.insert(part.name.as_str()) {
                            return Err(Error::InvalidManifest(format!(
                                "duplicate partition name in disk image {path}: {}",
                                part.name
                            )));
                        }
                        let end = part
                            .start_sector
                            .checked_add(part.sector_count)
                            .ok_or_else(|| {
                                Error::InvalidManifest(format!(
                                    "partition range overflow in disk image {path}"
                                ))
                            })?;
                        if let Some(ss) = sector_size {
                            let max_sectors = size.div_ceil(u64::from(*ss));
                            if end > max_sectors {
                                return Err(Error::InvalidManifest(format!(
                                    "partition {} extends past end of disk image {path}",
                                    part.name
                                )));
                            }
                        }
                    }
                }
                Entry::Dir { .. } => {}
                Entry::Symlink { target, .. } => {
                    if target.is_empty() || target.contains('\0') {
                        return Err(Error::InvalidManifest(format!(
                            "invalid symlink target in {path}"
                        )));
                    }
                }
            }
        }
        // A path must not be nested under a non-directory entry.
        for path in by_path.keys() {
            let mut prefix = *path;
            while let Some(idx) = prefix.rfind('/') {
                prefix = &prefix[..idx];
                if let Some(is_dir) = by_path.get(prefix) {
                    if !(*is_dir) {
                        return Err(Error::InvalidManifest(format!(
                            "entry {path} is nested under non-directory {prefix}"
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

impl ManifestDraft {
    pub fn validate(&self) -> crate::Result<()> {
        if self.format_version != FORMAT_VERSION {
            return Err(Error::InvalidManifest(format!(
                "unsupported format version {} (expected {FORMAT_VERSION})",
                self.format_version
            )));
        }
        validate_agent_id(&self.agent_id)?;
        validate_job_name(&self.job)?;
        // Reuse the full manifest validation with placeholder server fields.
        let probe = Manifest::from_draft(
            self.clone(),
            "probe".to_string(),
            "1970-01-01T00:00:00Z".to_string(),
        );
        probe.validate_common()
    }
}

pub fn validate_agent_id(id: &str) -> crate::Result<()> {
    if id.is_empty() || id.len() > 128 {
        return Err(Error::InvalidManifest(format!(
            "invalid agent id (length): {id:?}"
        )));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(Error::InvalidManifest(format!(
            "invalid agent id (characters): {id:?}"
        )));
    }
    Ok(())
}

pub fn validate_job_name(job: &str) -> crate::Result<()> {
    if job.is_empty() || job.len() > 64 {
        return Err(Error::InvalidManifest(format!(
            "invalid job name (length): {job:?}"
        )));
    }
    if !job
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(Error::InvalidManifest(format!(
            "invalid job name (characters): {job:?}"
        )));
    }
    Ok(())
}

fn validate_identifier(name: &str, value: &str) -> crate::Result<()> {
    if value.is_empty() || value.len() > 128 {
        return Err(Error::InvalidManifest(format!(
            "invalid {name} (length): {value:?}"
        )));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(Error::InvalidManifest(format!(
            "invalid {name} (characters): {value:?}"
        )));
    }
    Ok(())
}

/// Validate a snapshot-relative path: non-empty, `/` separated, relative, with
/// no `.`/`..` components, NUL bytes, backslashes, or `:` characters (to keep
/// the format portable to Windows agents).
pub fn validate_snapshot_path(path: &str) -> crate::Result<()> {
    if path.is_empty() {
        return Err(Error::InvalidPath("empty path".to_string()));
    }
    if path.len() > MAX_PATH_LEN {
        return Err(Error::InvalidPath(format!("path too long: {path:?}")));
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err(Error::InvalidPath(format!(
            "path must be relative without leading/trailing slash: {path:?}"
        )));
    }
    if path.contains('\0') || path.contains('\\') || path.contains(':') {
        return Err(Error::InvalidPath(format!(
            "path contains unsupported characters: {path:?}"
        )));
    }
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(Error::InvalidPath(format!(
                "path contains invalid component: {path:?}"
            )));
        }
        if component.chars().any(|c| c.is_control()) {
            return Err(Error::InvalidPath(format!(
                "path contains control characters: {path:?}"
            )));
        }
    }
    Ok(())
}

/// Return true if `path` is a valid SHA-256 hex hash (helper for handlers).
pub fn is_hash(s: &str) -> bool {
    is_valid_hash(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256_hex;

    fn sample_manifest() -> Manifest {
        let content = b"hello world";
        Manifest {
            format_version: FORMAT_VERSION,
            snapshot_id: "20260101T000000Z-abcd1234".to_string(),
            agent_id: "laptop".to_string(),
            job: "docs".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            status: SnapshotStatus::Complete,
            entries: vec![
                Entry::Dir {
                    path: "home/user/docs".to_string(),
                    mode: Some(0o755),
                    mtime: None,
                },
                Entry::File {
                    path: "home/user/docs/a.txt".to_string(),
                    size: content.len() as u64,
                    content_hash: sha256_hex(content),
                    blocks: vec![BlockRef {
                        hash: sha256_hex(content),
                        size: content.len() as u64,
                    }],
                    mode: Some(0o644),
                    mtime: Some(1),
                },
            ],
        }
    }

    #[test]
    fn roundtrip_json() {
        let manifest = sample_manifest();
        manifest.validate().unwrap();
        let json = serde_json::to_string(&manifest).unwrap();
        let back: Manifest = serde_json::from_str(&json).unwrap();
        assert_eq!(manifest, back);
    }

    #[test]
    fn rejects_bad_paths() {
        for bad in [
            "", "/abs", "a/../b", "./a", "a//b", "a/", "a\\b", "c:foo", "a\0b",
        ] {
            assert!(validate_snapshot_path(bad).is_err(), "accepted {bad:?}");
        }
        assert!(validate_snapshot_path("home/user/file.txt").is_ok());
    }

    #[test]
    fn rejects_duplicate_and_under_file_entries() {
        let mut manifest = sample_manifest();
        manifest.entries.push(Entry::Dir {
            path: "home/user/docs/a.txt/child".to_string(),
            mode: None,
            mtime: None,
        });
        assert!(manifest.validate().is_err());
        let mut dup = sample_manifest();
        dup.entries.push(Entry::Dir {
            path: "home/user/docs".to_string(),
            mode: None,
            mtime: None,
        });
        assert!(dup.validate().is_err());
    }

    #[test]
    fn rejects_size_mismatch() {
        let mut manifest = sample_manifest();
        if let Entry::File { size, .. } = &mut manifest.entries[1] {
            *size += 1;
        }
        assert!(manifest.validate().is_err());
    }

    #[test]
    fn rejects_unknown_fields() {
        let json = r#"{"format_version":1,"snapshot_id":"s","agent_id":"a","job":"j","created_at":"2026-01-01T00:00:00Z","status":"complete","entries":[],"extra":1}"#;
        assert!(serde_json::from_str::<Manifest>(json).is_err());
    }
}

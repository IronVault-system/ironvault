//! Shared backup engine: walks configured sources, chunks files, uploads
//! missing blocks through a [`BlockSink`], and produces a [`ManifestDraft`].
//!
//! Per-file read failures are recorded and the resulting snapshot is marked
//! `partial`; they are never silently reported as fully successful.

use std::collections::HashSet;
use std::fs::File;
use std::path::{Component, Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::chunk::chunk_reader;
use crate::error::{Error, Result};
use crate::hash::{sha256_hex, ContentHasher};
use crate::manifest::{
    validate_snapshot_path, BlockRef, Entry, ManifestDraft, SnapshotStatus, FORMAT_VERSION,
};
use crate::store::Repository;

/// Destination for content blocks. Implemented by the local repository and by
/// the remote agent client.
pub trait BlockSink {
    /// Return true if the block already exists on the server.
    fn has_block(&self, hash: &str) -> Result<bool>;
    /// Upload a block; returns true if newly stored, false if deduplicated.
    fn put_block(&self, hash: &str, data: &[u8]) -> Result<bool>;
}

impl BlockSink for Repository {
    fn has_block(&self, hash: &str) -> Result<bool> {
        Repository::block_exists(self, hash)
    }

    fn put_block(&self, hash: &str, data: &[u8]) -> Result<bool> {
        Repository::put_block(self, hash, data)
    }
}

#[derive(Debug, Clone)]
pub struct BackupRequest<'a> {
    pub agent_id: &'a str,
    pub job: &'a str,
    pub sources: &'a [PathBuf],
    pub excludes: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileError {
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupStats {
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    #[serde(default)]
    pub disk_images: u64,
    pub bytes: u64,
    pub blocks_new: u64,
    pub blocks_reused: u64,
    pub file_errors: u64,
}

#[derive(Debug, Clone)]
pub struct BackupOutcome {
    pub draft: ManifestDraft,
    pub errors: Vec<FileError>,
    pub stats: BackupStats,
}

fn build_exclude_set(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(pattern)
            .map_err(|e| Error::Config(format!("invalid exclude pattern {pattern:?}: {e}")))?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|e| Error::Config(format!("invalid exclude patterns: {e}")))
}

/// Convert an absolute path into a validated snapshot-relative path by
/// lexically normalizing `.`/`..` and stripping the leading root.
pub fn snapshot_path_for_absolute(path: &Path) -> Result<String> {
    if !path.is_absolute() {
        return Err(Error::InvalidPath(format!(
            "source path must be absolute: {}",
            path.display()
        )));
    }
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return Err(Error::InvalidPath(format!(
                        "path escapes filesystem root: {}",
                        path.display()
                    )));
                }
            }
            Component::Normal(s) => {
                let s = s.to_str().ok_or_else(|| {
                    Error::InvalidPath(format!("path is not valid UTF-8: {}", path.display()))
                })?;
                parts.push(s.to_string());
            }
            Component::Prefix(prefix) => match prefix.kind() {
                // Windows drive paths are mapped with the drive letter as the
                // first snapshot path component: C:\Users\a -> C/Users/a.
                std::path::Prefix::Disk(letter) | std::path::Prefix::VerbatimDisk(letter) => {
                    parts.push((letter as char).to_ascii_uppercase().to_string());
                }
                other => {
                    return Err(Error::InvalidPath(format!(
                        "unsupported path prefix {other:?}: {}",
                        path.display()
                    )));
                }
            },
        }
    }
    if parts.is_empty() {
        return Err(Error::InvalidPath(
            "cannot back up the filesystem root".to_string(),
        ));
    }
    let joined = parts.join("/");
    validate_snapshot_path(&joined)?;
    Ok(joined)
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    Some(meta.mode() & 0o7777)
}

#[cfg(not(unix))]
fn mode_of(_meta: &std::fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
fn mtime_of(meta: &std::fs::Metadata) -> Option<i64> {
    use std::os::unix::fs::MetadataExt;
    Some(meta.mtime())
}

#[cfg(not(unix))]
fn mtime_of(meta: &std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
}

/// Perform the backup scan and upload described by `request`.
pub fn run_backup(sink: &dyn BlockSink, request: &BackupRequest<'_>) -> Result<BackupOutcome> {
    let mappings: Vec<(PathBuf, PathBuf)> = request
        .sources
        .iter()
        .map(|source| (source.clone(), source.clone()))
        .collect();
    run_backup_mapped(
        sink,
        request.agent_id,
        request.job,
        &mappings,
        request.excludes,
    )
}

/// Perform a backup using explicit `(logical_source, actual_source)` pairs.
///
/// Snapshot paths are derived from the logical source (so consistency
/// mechanisms such as Windows VSS can read files through a shadow copy while
/// recording the original drive paths), while file content and metadata are
/// read from the actual source path.
pub fn run_backup_mapped(
    sink: &dyn BlockSink,
    agent_id: &str,
    job: &str,
    sources: &[(PathBuf, PathBuf)],
    excludes: &[String],
) -> Result<BackupOutcome> {
    let excludes = build_exclude_set(excludes)?;
    let mut entries: Vec<Entry> = Vec::new();
    let mut errors: Vec<FileError> = Vec::new();
    let mut stats = BackupStats::default();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut known_blocks: HashSet<String> = HashSet::new();

    if sources.is_empty() {
        return Err(Error::Config("backup job has no source paths".to_string()));
    }

    for (logical_source, actual_source) in sources {
        let base = snapshot_path_for_absolute(logical_source)?;
        let root_meta = match std::fs::symlink_metadata(actual_source) {
            Ok(m) => m,
            Err(e) => {
                errors.push(FileError {
                    path: base,
                    message: format!(
                        "cannot access source {} (read via {}): {e}",
                        logical_source.display(),
                        actual_source.display()
                    ),
                });
                continue;
            }
        };

        let walker = WalkDir::new(actual_source)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                if e.path() == actual_source.as_path() {
                    return true;
                }
                let rel = match e.path().strip_prefix(actual_source) {
                    Ok(r) => r,
                    Err(_) => return true,
                };
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                !excludes.is_match(rel_str.as_str())
            });

        for walked in walker {
            let dir_entry = match walked {
                Ok(e) => e,
                Err(e) => {
                    let path = e
                        .path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| actual_source.display().to_string());
                    errors.push(FileError {
                        path,
                        message: format!("walk error: {e}"),
                    });
                    continue;
                }
            };
            let path = dir_entry.path();
            let rel = match path.strip_prefix(actual_source) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let snapshot_path = if rel.as_os_str().is_empty() {
                base.clone()
            } else {
                format!("{base}/{rel_str}")
            };
            if let Err(e) = validate_snapshot_path(&snapshot_path) {
                errors.push(FileError {
                    path: snapshot_path.clone(),
                    message: format!("unsupported path: {e}"),
                });
                continue;
            }

            let meta = match std::fs::symlink_metadata(path) {
                Ok(m) => m,
                Err(e) => {
                    errors.push(FileError {
                        path: snapshot_path,
                        message: format!("cannot stat: {e}"),
                    });
                    continue;
                }
            };

            let file_type = meta.file_type();
            let entry = if file_type.is_dir() {
                stats.directories += 1;
                Entry::Dir {
                    path: snapshot_path.clone(),
                    mode: mode_of(&meta),
                    mtime: mtime_of(&meta),
                }
            } else if file_type.is_symlink() {
                match std::fs::read_link(path) {
                    Ok(target) => match target.to_str() {
                        Some(t) if !t.is_empty() && !t.contains('\0') => {
                            stats.symlinks += 1;
                            Entry::Symlink {
                                path: snapshot_path.clone(),
                                target: t.to_string(),
                                mtime: mtime_of(&meta),
                            }
                        }
                        _ => {
                            errors.push(FileError {
                                path: snapshot_path.clone(),
                                message: "symlink target is not valid UTF-8 or is empty"
                                    .to_string(),
                            });
                            continue;
                        }
                    },
                    Err(e) => {
                        errors.push(FileError {
                            path: snapshot_path.clone(),
                            message: format!("cannot read symlink: {e}"),
                        });
                        continue;
                    }
                }
            } else if file_type.is_file() {
                let mut file = match File::open(path) {
                    Ok(f) => f,
                    Err(e) => {
                        errors.push(FileError {
                            path: snapshot_path.clone(),
                            message: format!("cannot open: {e}"),
                        });
                        continue;
                    }
                };
                let mut blocks: Vec<BlockRef> = Vec::new();
                let mut hasher = ContentHasher::new();
                let mut total: u64 = 0;
                let mut new_blocks = 0u64;
                let mut reused_blocks = 0u64;
                let mut read_error: Option<String> = None;

                let mut chunker = chunk_reader(&mut file);
                for chunk in chunker.by_ref() {
                    let chunk = match chunk {
                        Ok(c) => c,
                        Err(e) => {
                            read_error = Some(format!("read error: {e}"));
                            break;
                        }
                    };
                    let hash = sha256_hex(&chunk);
                    let size = chunk.len() as u64;
                    if known_blocks.contains(&hash) {
                        reused_blocks += 1;
                    } else if sink.has_block(&hash)? {
                        known_blocks.insert(hash.clone());
                        reused_blocks += 1;
                    } else if sink.put_block(&hash, &chunk)? {
                        known_blocks.insert(hash.clone());
                        new_blocks += 1;
                    } else {
                        known_blocks.insert(hash.clone());
                        reused_blocks += 1;
                    }
                    hasher.update(&chunk);
                    total += size;
                    blocks.push(BlockRef { hash, size });
                }
                drop(chunker);

                if let Some(message) = read_error {
                    errors.push(FileError {
                        path: snapshot_path,
                        message,
                    });
                    continue;
                }
                if let Ok(meta_after) = std::fs::metadata(path) {
                    if meta_after.len() != total {
                        errors.push(FileError {
                            path: snapshot_path,
                            message: format!(
                                "file size changed while reading ({} != {})",
                                meta_after.len(),
                                total
                            ),
                        });
                        continue;
                    }
                }
                stats.files += 1;
                stats.bytes += total;
                stats.blocks_new += new_blocks;
                stats.blocks_reused += reused_blocks;
                Entry::File {
                    path: snapshot_path.clone(),
                    size: total,
                    content_hash: hasher.finalize_hex(),
                    blocks,
                    mode: mode_of(&meta),
                    mtime: mtime_of(&meta),
                }
            } else {
                errors.push(FileError {
                    path: snapshot_path.clone(),
                    message: "unsupported file type (not a regular file, directory, or symlink)"
                        .to_string(),
                });
                continue;
            };

            if !seen_paths.insert(entry.path().to_string()) {
                return Err(Error::InvalidManifest(format!(
                    "duplicate snapshot path {} (overlapping backup sources?)",
                    entry.path()
                )));
            }
            entries.push(entry);
        }

        // Keep the source metadata variable meaningful for future checks.
        let _ = &root_meta;
    }

    if entries.is_empty() {
        return Err(Error::Conflict(
            "backup produced no entries; refusing to commit an empty snapshot".to_string(),
        ));
    }

    entries.sort_by(|a, b| a.path().cmp(b.path()));

    let status = if errors.is_empty() {
        SnapshotStatus::Complete
    } else {
        SnapshotStatus::Partial
    };
    stats.file_errors = errors.len() as u64;

    let draft = ManifestDraft {
        format_version: FORMAT_VERSION,
        agent_id: agent_id.to_string(),
        job: job.to_string(),
        status,
        entries,
    };
    draft.validate()?;

    Ok(BackupOutcome {
        draft,
        errors,
        stats,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MemorySink {
        blocks: Mutex<HashMap<String, Vec<u8>>>,
    }

    impl BlockSink for MemorySink {
        fn has_block(&self, hash: &str) -> Result<bool> {
            Ok(self.blocks.lock().unwrap().contains_key(hash))
        }

        fn put_block(&self, hash: &str, data: &[u8]) -> Result<bool> {
            let actual = sha256_hex(data);
            if actual != hash {
                return Err(Error::HashMismatch {
                    what: "block".to_string(),
                    expected: hash.to_string(),
                    actual,
                });
            }
            let mut map = self.blocks.lock().unwrap();
            Ok(map.insert(hash.to_string(), data.to_vec()).is_none())
        }
    }

    #[test]
    fn backs_up_files_dirs_symlinks_and_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), b"hello").unwrap();
        std::fs::write(src.join("sub/b.txt"), b"world").unwrap();
        std::fs::write(src.join("sub/skip.tmp"), b"skip me").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.txt", src.join("link")).unwrap();

        let sink = MemorySink::default();
        let req = BackupRequest {
            agent_id: "agent",
            job: "test",
            sources: std::slice::from_ref(&src),
            excludes: &["*.tmp".to_string()],
        };
        let out = run_backup(&sink, &req).unwrap();
        assert_eq!(out.draft.status, SnapshotStatus::Complete);
        assert!(out.errors.is_empty());
        let paths: Vec<&str> = out.draft.entries.iter().map(|e| e.path()).collect();
        assert!(paths.iter().any(|p| p.ends_with("src/a.txt")));
        assert!(paths.iter().any(|p| p.ends_with("src/sub/b.txt")));
        assert!(!paths.iter().any(|p| p.ends_with("skip.tmp")));
        #[cfg(unix)]
        assert!(paths.iter().any(|p| p.ends_with("src/link")));
        assert_eq!(out.stats.files, 2);
        assert_eq!(out.stats.bytes, 10);
    }

    #[test]
    fn second_backup_reuses_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), vec![7u8; 300_000]).unwrap();

        let sink = MemorySink::default();
        let req = BackupRequest {
            agent_id: "agent",
            job: "test",
            sources: std::slice::from_ref(&src),
            excludes: &[],
        };
        let first = run_backup(&sink, &req).unwrap();
        assert!(first.stats.blocks_new > 0);
        let second = run_backup(&sink, &req).unwrap();
        assert_eq!(second.stats.blocks_new, 0);
        assert_eq!(second.stats.blocks_reused, first.stats.blocks_new);
    }

    #[test]
    fn mapped_sources_record_logical_paths_but_read_actual_files() {
        let dir = tempfile::tempdir().unwrap();
        let actual = dir.path().join("shadow/docs");
        std::fs::create_dir_all(&actual).unwrap();
        std::fs::write(actual.join("hello.txt"), b"shadow content").unwrap();
        let logical = PathBuf::from("/original/volume/docs");
        let sink = MemorySink::default();
        let out = run_backup_mapped(&sink, "agent", "job", &[(logical, actual)], &[]).unwrap();
        assert_eq!(out.draft.status, SnapshotStatus::Complete);
        let paths: Vec<&str> = out.draft.entries.iter().map(|e| e.path()).collect();
        assert!(paths.contains(&"original/volume/docs"));
        assert!(paths.contains(&"original/volume/docs/hello.txt"));
        assert!(!paths.iter().any(|p| p.contains("shadow")));
        assert_eq!(out.stats.files, 1);
        assert_eq!(out.stats.bytes, 14);
    }

    #[test]
    fn missing_source_is_partial_error() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"data").unwrap();
        let missing = dir.path().join("does-not-exist");
        let sink = MemorySink::default();
        let req = BackupRequest {
            agent_id: "agent",
            job: "test",
            sources: &[src, missing],
            excludes: &[],
        };
        let out = run_backup(&sink, &req).unwrap();
        assert_eq!(out.draft.status, SnapshotStatus::Partial);
        assert_eq!(out.errors.len(), 1);
    }

    #[test]
    fn source_path_normalization_rejects_relative_and_escapes() {
        assert!(snapshot_path_for_absolute(Path::new("relative/path")).is_err());
        assert!(snapshot_path_for_absolute(Path::new("/a/../../b")).is_err());
        assert_eq!(
            snapshot_path_for_absolute(Path::new("/home/u/../u/docs")).unwrap(),
            "home/u/docs"
        );
    }
}

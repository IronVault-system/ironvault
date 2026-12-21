//! Shared restore engine used by the CLI, GUI, and future Live Recovery.
//!
//! Restore workflow for each file:
//! 1. validate the snapshot-relative path and target location,
//! 2. resolve blocks, verifying each block hash,
//! 3. write reconstructed content to a temporary file in the target directory,
//! 4. verify total size and whole-file content hash,
//! 5. check the target, optionally preserving the existing version,
//! 6. atomically rename the temporary file into place where supported.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::hash::{sha256_hex, ContentHasher};
use crate::manifest::{validate_snapshot_path, Entry, Manifest};
use crate::store::Repository;

/// Source of verified blocks for restore and diff operations.
pub trait BlockReader {
    fn get_block(&self, hash: &str) -> Result<Vec<u8>>;
}

impl BlockReader for Repository {
    fn get_block(&self, hash: &str) -> Result<Vec<u8>> {
        Repository::get_block(self, hash)
    }
}

#[derive(Debug, Clone)]
pub enum RestoreTarget {
    /// Restore to the original absolute locations encoded in snapshot paths.
    ///
    /// On Unix this is `/` joined with the snapshot path. On Windows the first
    /// snapshot path component is the drive letter (for example a Windows
    /// source `C:\Users\alice\docs` is stored as `C/Users/alice/docs` and is
    /// restored to `C:\Users\alice\docs`).
    Original,
    /// Restore beneath this directory, appending the snapshot-relative path
    /// (for example `<dir>/C/Users/alice/docs/...` for a Windows snapshot).
    Directory(PathBuf),
}

#[derive(Debug, Clone)]
pub struct RestoreOptions {
    pub target: RestoreTarget,
    /// Required to replace an existing target path.
    pub overwrite: bool,
    /// When replacing an existing target, copy/relink it to a sibling
    /// `<name>.ironvault-backup-<timestamp>` first.
    pub preserve_existing: bool,
}

#[cfg(unix)]
fn original_location(rel: &str) -> Result<(PathBuf, String)> {
    Ok((PathBuf::from("/"), rel.to_string()))
}

#[cfg(windows)]
fn original_location(rel: &str) -> Result<(PathBuf, String)> {
    let (first, rest) = match rel.split_once('/') {
        Some((first, rest)) => (first, rest),
        None => (rel, ""),
    };
    let bytes = first.as_bytes();
    if bytes.len() == 1 && bytes[0].is_ascii_alphabetic() && !rest.is_empty() {
        let root = PathBuf::from(format!("{}:\\", first.to_ascii_uppercase()));
        Ok((root, rest.to_string()))
    } else {
        Err(Error::InvalidPath(format!(
            "cannot map snapshot path {rel:?} to an original Windows location (expected a drive letter component)"
        )))
    }
}

#[cfg(not(any(unix, windows)))]
fn original_location(_rel: &str) -> Result<(PathBuf, String)> {
    Err(Error::Unsupported(
        "restoring to original locations is not supported on this platform".to_string(),
    ))
}

/// Resolve an entry to `(root, relative_path)` for the selected target.
fn resolve_destination(entry: &Entry, directory_root: Option<&Path>) -> Result<(PathBuf, String)> {
    match directory_root {
        Some(root) => Ok((root.to_path_buf(), entry.path().to_string())),
        None => original_location(entry.path()),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub restored_files: Vec<String>,
    pub restored_directories: Vec<String>,
    pub restored_symlinks: Vec<String>,
    pub backups_created: Vec<String>,
    /// Files whose replacement was scheduled for the next reboot because the
    /// destination was locked/in use (Windows only).
    #[serde(default)]
    pub pending_reboot: Vec<String>,
    pub bytes_written: u64,
}

/// Select the entry at `path` and, if it is a directory, everything beneath it.
pub fn select_entries<'a>(manifest: &'a Manifest, path: &str) -> Result<Vec<&'a Entry>> {
    validate_snapshot_path(path)?;
    let prefix = format!("{path}/");
    let mut selected: Vec<&Entry> = manifest
        .entries
        .iter()
        .filter(|e| e.path() == path || e.path().starts_with(&prefix))
        .collect();
    if selected.is_empty() {
        return Err(Error::InvalidPath(format!(
            "path not found in snapshot {}: {path}",
            manifest.snapshot_id
        )));
    }
    // Directories first (shallowest first), then files and symlinks by path.
    selected.sort_by(|a, b| {
        let a_dir = a.is_dir();
        let b_dir = b.is_dir();
        b_dir.cmp(&a_dir).then_with(|| a.path().cmp(b.path()))
    });
    Ok(selected)
}

fn random_suffix() -> String {
    let mut buf = [0u8; 6];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

/// Read and verify the complete content of a file entry, with an optional
/// size limit (used by diff).
pub fn read_file_content(
    reader: &dyn BlockReader,
    entry: &Entry,
    max_bytes: Option<u64>,
) -> Result<Vec<u8>> {
    let (path, size, content_hash, blocks) = match entry {
        Entry::File {
            path,
            size,
            content_hash,
            blocks,
            ..
        } => (path, *size, content_hash, blocks),
        _ => {
            return Err(Error::Unsupported(format!(
                "entry {} is not a regular file",
                entry.path()
            )))
        }
    };
    if let Some(limit) = max_bytes {
        if size > limit {
            return Err(Error::Unsupported(format!(
                "file {path} is too large ({size} bytes)",
            )));
        }
    }
    let mut out = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    let mut hasher = ContentHasher::new();
    for block in blocks {
        let data = reader.get_block(&block.hash)?;
        if data.len() as u64 != block.size {
            return Err(Error::HashMismatch {
                what: format!("block {} size", block.hash),
                expected: block.size.to_string(),
                actual: data.len().to_string(),
            });
        }
        let actual = sha256_hex(&data);
        if actual != block.hash {
            return Err(Error::HashMismatch {
                what: format!("block {} in {path}", block.hash),
                expected: block.hash.clone(),
                actual,
            });
        }
        hasher.update(&data);
        out.extend_from_slice(&data);
    }
    if out.len() as u64 != size {
        return Err(Error::HashMismatch {
            what: format!("file {path} size"),
            expected: size.to_string(),
            actual: out.len().to_string(),
        });
    }
    let actual_hash = hasher.finalize_hex();
    if actual_hash != *content_hash {
        return Err(Error::HashMismatch {
            what: format!("file {path} content"),
            expected: content_hash.clone(),
            actual: actual_hash,
        });
    }
    Ok(out)
}

/// Resolve a snapshot-relative path under `root`, rejecting existing symlinks
/// in intermediate path components so a malicious repository/state cannot
/// redirect writes outside the target root. Parent directories are created.
fn prepare_parent(root: &Path, rel: &str) -> Result<PathBuf> {
    validate_snapshot_path(rel)?;
    let components: Vec<&str> = rel.split('/').collect();
    let mut cur = root.to_path_buf();
    for comp in &components[..components.len() - 1] {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(Error::UnsafePath(cur));
                }
                if !meta.is_dir() {
                    return Err(Error::Conflict(format!(
                        "{} exists and is not a directory",
                        cur.display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(cur.join(components[components.len() - 1]))
}

fn prepare_dir(root: &Path, rel: &str) -> Result<PathBuf> {
    validate_snapshot_path(rel)?;
    let mut cur = root.to_path_buf();
    for comp in rel.split('/') {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(Error::UnsafePath(cur));
                }
                if !meta.is_dir() {
                    return Err(Error::Conflict(format!(
                        "{} exists and is not a directory",
                        cur.display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(cur)
}

fn timestamp_tag() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

fn backup_existing(dest: &Path) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(dest)?;
    if meta.is_dir() {
        return Err(Error::Conflict(format!(
            "refusing to replace existing directory {} with a file",
            dest.display()
        )));
    }
    let parent = dest
        .parent()
        .ok_or_else(|| Error::Conflict(format!("target has no parent: {}", dest.display())))?;
    let name = dest
        .file_name()
        .ok_or_else(|| Error::Conflict(format!("target has no name: {}", dest.display())))?
        .to_string_lossy()
        .to_string();
    let tag = timestamp_tag();
    let mut counter = 0u32;
    let backup_path = loop {
        let candidate_name = if counter == 0 {
            format!("{name}.ironvault-backup-{tag}")
        } else {
            format!("{name}.ironvault-backup-{tag}-{counter}")
        };
        let candidate = parent.join(candidate_name);
        if fs::symlink_metadata(&candidate).is_err() {
            break candidate;
        }
        counter += 1;
    };
    if meta.file_type().is_symlink() {
        let target = fs::read_link(dest)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &backup_path)?;
        #[cfg(not(unix))]
        {
            let _ = target;
            return Err(Error::Unsupported(
                "preserving existing symlinks is not implemented on this platform".to_string(),
            ));
        }
    } else {
        fs::copy(dest, &backup_path)?;
        // FlushFileBuffers on Windows requires a writable handle, so open the
        // preserved copy read+write before syncing it.
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&backup_path)?;
        f.sync_all()?;
    }
    Ok(backup_path)
}

#[cfg(unix)]
fn apply_mode(path: &Path, mode: Option<u32>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(mode) = mode {
        fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn apply_mode(_path: &Path, _mode: Option<u32>) -> Result<()> {
    Ok(())
}

#[allow(deprecated)]
fn apply_mtime(path: &Path, mtime: Option<i64>) -> Result<()> {
    if let Some(secs) = mtime {
        let ft = filetime::FileTime::from_unix_time(secs, 0);
        filetime::set_file_mtime(path, ft)?;
    }
    Ok(())
}

fn sync_parent(path: &Path) {
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
}

/// Atomically replace `dest` with `tmp` on Unix. On Windows, `MoveFileExW`
/// replacement can fail with access denied when another process briefly holds
/// the destination open; fall back to removing the (already preserved, if
/// requested) destination and renaming the fully written temporary file.
fn replace_path(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    match fs::rename(tmp, dest) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            #[cfg(windows)]
            {
                if fs::symlink_metadata(dest).is_ok() {
                    fs::remove_file(dest)?;
                    return fs::rename(tmp, dest);
                }
            }
            Err(first_err)
        }
    }
}

#[cfg(windows)]
fn schedule_replace_on_reboot(tmp: &Path, dest: &Path) -> std::io::Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_DELAY_UNTIL_REBOOT: u32 = 0x4;
    let from: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = dest.as_os_str().encode_wide().chain(Some(0)).collect();
    let ok = unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_DELAY_UNTIL_REBOOT,
        )
    };
    if ok != 0 {
        Ok(true)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Replace `dest` with `tmp`. Returns `Ok(true)` when the replacement happened
/// immediately, or `Ok(false)` when it was scheduled for the next reboot
/// because the destination is locked (Windows). On failure returns an error and
/// leaves the temporary file for the caller to clean up.
fn replace_path_or_pending(tmp: &Path, dest: &Path) -> std::io::Result<bool> {
    match replace_path(tmp, dest) {
        Ok(()) => Ok(true),
        Err(first_err) => {
            #[cfg(windows)]
            {
                match schedule_replace_on_reboot(tmp, dest) {
                    Ok(pending) => Ok(!pending),
                    Err(_) => Err(first_err),
                }
            }
            #[cfg(not(windows))]
            {
                Err(first_err)
            }
        }
    }
}

fn restore_file(
    reader: &dyn BlockReader,
    entry: &Entry,
    root: &Path,
    rel: &str,
    opts: &RestoreOptions,
    report: &mut RestoreReport,
) -> Result<()> {
    let (path, size, content_hash, blocks, mode, mtime) = match entry {
        Entry::File {
            path,
            size,
            content_hash,
            blocks,
            mode,
            mtime,
        } => (path, *size, content_hash, blocks, *mode, *mtime),
        _ => unreachable!("restore_file called with non-file entry"),
    };
    let dest = prepare_parent(root, rel)?;
    let existing = match fs::symlink_metadata(&dest) {
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if existing.is_some() {
        if !opts.overwrite {
            return Err(Error::Conflict(format!(
                "target already exists (use overwrite): {}",
                dest.display()
            )));
        }
        if existing.as_ref().is_some_and(|m| m.is_dir()) {
            return Err(Error::Conflict(format!(
                "refusing to replace directory {} with a file",
                dest.display()
            )));
        }
    }

    let tmp_path = dest
        .parent()
        .expect("dest has parent")
        .join(format!(".ironvault-tmp-{}", random_suffix()));
    let write_result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        let mut hasher = ContentHasher::new();
        let mut total: u64 = 0;
        for block in blocks {
            let data = reader.get_block(&block.hash)?;
            if data.len() as u64 != block.size {
                return Err(Error::HashMismatch {
                    what: format!("block {} size", block.hash),
                    expected: block.size.to_string(),
                    actual: data.len().to_string(),
                });
            }
            let actual = sha256_hex(&data);
            if actual != block.hash {
                return Err(Error::HashMismatch {
                    what: format!("block {} in {path}", block.hash),
                    expected: block.hash.clone(),
                    actual,
                });
            }
            hasher.update(&data);
            file.write_all(&data)?;
            total += data.len() as u64;
        }
        file.flush()?;
        if total != size {
            return Err(Error::HashMismatch {
                what: format!("file {path} size"),
                expected: size.to_string(),
                actual: total.to_string(),
            });
        }
        let actual_hash = hasher.finalize_hex();
        if actual_hash != *content_hash {
            return Err(Error::HashMismatch {
                what: format!("file {path} content"),
                expected: content_hash.clone(),
                actual: actual_hash,
            });
        }
        apply_mode(&tmp_path, mode)?;
        apply_mtime(&tmp_path, mtime)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    if existing.is_some() && opts.preserve_existing {
        match backup_existing(&dest) {
            Ok(backup) => report.backups_created.push(backup.display().to_string()),
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(e);
            }
        }
    }

    let applied = match replace_path_or_pending(&tmp_path, &dest) {
        Ok(applied) => applied,
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.into());
        }
    };
    if applied {
        sync_parent(&dest);
        report.restored_files.push(path.clone());
    } else {
        report.pending_reboot.push(path.clone());
    }
    report.bytes_written += total_size(blocks);
    Ok(())
}

fn total_size(blocks: &[crate::manifest::BlockRef]) -> u64 {
    blocks.iter().map(|b| b.size).sum()
}

fn restore_symlink(
    entry: &Entry,
    root: &Path,
    rel: &str,
    opts: &RestoreOptions,
    report: &mut RestoreReport,
) -> Result<()> {
    let (path, target) = match entry {
        Entry::Symlink { path, target, .. } => (path, target),
        _ => unreachable!(),
    };
    let dest = prepare_parent(root, rel)?;
    let existing = match fs::symlink_metadata(&dest) {
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if existing.is_some() {
        if !opts.overwrite {
            return Err(Error::Conflict(format!(
                "target already exists (use overwrite): {}",
                dest.display()
            )));
        }
        if existing.as_ref().is_some_and(|m| m.is_dir()) {
            return Err(Error::Conflict(format!(
                "refusing to replace directory {} with a symlink",
                dest.display()
            )));
        }
    }
    #[cfg(unix)]
    {
        let tmp_path = dest
            .parent()
            .expect("dest has parent")
            .join(format!(".ironvault-tmp-{}", random_suffix()));
        std::os::unix::fs::symlink(target, &tmp_path)?;
        if existing.is_some() && opts.preserve_existing {
            match backup_existing(&dest) {
                Ok(backup) => report.backups_created.push(backup.display().to_string()),
                Err(e) => {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(e);
                }
            }
        }
        let applied = match replace_path_or_pending(&tmp_path, &dest) {
            Ok(applied) => applied,
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(e.into());
            }
        };
        if applied {
            sync_parent(&dest);
            report.restored_symlinks.push(path.clone());
        } else {
            report.pending_reboot.push(path.clone());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let tmp_path = dest
            .parent()
            .expect("dest has parent")
            .join(format!(".ironvault-tmp-{}", random_suffix()));
        let link_result = std::os::windows::fs::symlink_file(target, &tmp_path)
            .or_else(|_| std::os::windows::fs::symlink_dir(target, &tmp_path));
        if let Err(e) = link_result {
            return Err(Error::Io(e));
        }
        if existing.is_some() && opts.preserve_existing {
            match backup_existing(&dest) {
                Ok(backup) => report.backups_created.push(backup.display().to_string()),
                Err(e) => {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(e);
                }
            }
        }
        let applied = match replace_path_or_pending(&tmp_path, &dest) {
            Ok(applied) => applied,
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(e.into());
            }
        };
        if applied {
            sync_parent(&dest);
            report.restored_symlinks.push(path.clone());
        } else {
            report.pending_reboot.push(path.clone());
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, target, root, rel, opts, report, dest);
        Err(Error::Unsupported(
            "symlink restore is not implemented on this platform".to_string(),
        ))
    }
}

/// Restore the selected entries to their original locations or beneath the
/// configured directory, depending on `opts.target`.
pub fn restore_entries(
    reader: &dyn BlockReader,
    entries: &[&Entry],
    opts: &RestoreOptions,
) -> Result<RestoreReport> {
    let directory_root: Option<PathBuf> = match &opts.target {
        RestoreTarget::Original => None,
        RestoreTarget::Directory(dir) => {
            fs::create_dir_all(dir)?;
            let root = fs::canonicalize(dir)?;
            let root_meta = fs::metadata(&root)?;
            if !root_meta.is_dir() {
                return Err(Error::Conflict(format!(
                    "restore target is not a directory: {}",
                    root.display()
                )));
            }
            Some(root)
        }
    };
    // Validate all entry paths before writing anything.
    for entry in entries {
        validate_snapshot_path(entry.path())?;
    }

    let mut report = RestoreReport::default();
    // Restore directories first (shallowest to deepest), deferring permissions
    // until after children have been written.
    let mut dir_modes: Vec<(PathBuf, Option<u32>, Option<i64>)> = Vec::new();
    for entry in entries {
        if let Entry::Dir { path, mode, mtime } = entry {
            let (root, rel) = resolve_destination(entry, directory_root.as_deref())?;
            let dir = prepare_dir(&root, &rel)?;
            dir_modes.push((dir, *mode, *mtime));
            report.restored_directories.push(path.clone());
        }
    }
    for entry in entries {
        match entry {
            Entry::Dir { .. } => {}
            Entry::File { .. } => {
                let (root, rel) = resolve_destination(entry, directory_root.as_deref())?;
                restore_file(reader, entry, &root, &rel, opts, &mut report)?;
            }
            Entry::Symlink { .. } => {
                let (root, rel) = resolve_destination(entry, directory_root.as_deref())?;
                restore_symlink(entry, &root, &rel, opts, &mut report)?;
            }
            Entry::DiskImage { path, .. } => {
                return Err(Error::Unsupported(format!(
                    "snapshot entry {path} is a disk image; use the disk restore workflow (ironvault-recovery restore-disk)"
                )));
            }
        }
    }
    // Apply directory metadata deepest-first so read-only directories do not
    // block restoring their children.
    dir_modes.sort_by_key(|a| std::cmp::Reverse(a.0.components().count()));
    for (dir, mode, mtime) in dir_modes {
        apply_mode(&dir, mode)?;
        apply_mtime(&dir, mtime)?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::{run_backup, BackupRequest};
    use crate::manifest::SnapshotStatus;

    fn backup_into_repo(dir: &tempfile::TempDir, src: &Path) -> (Repository, Manifest) {
        let repo = Repository::open(dir.path().join("repo")).unwrap();
        let req = BackupRequest {
            agent_id: "agent",
            job: "job",
            sources: &[src.to_path_buf()],
            excludes: &[],
        };
        let out = run_backup(&repo, &req).unwrap();
        assert_eq!(out.draft.status, SnapshotStatus::Complete);
        let manifest = repo.commit(out.draft).unwrap();
        (repo, manifest)
    }

    #[test]
    fn restore_to_alternate_location_roundtrips_content() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("workspace/docs");
        fs::create_dir_all(&src).unwrap();
        let content: Vec<u8> = (0..500_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(src.join("big.bin"), &content).unwrap();
        fs::write(src.join("small.txt"), b"hello world").unwrap();

        let (repo, manifest) = backup_into_repo(&dir, &src);
        let rel_docs = manifest
            .entries
            .iter()
            .find(|e| e.is_dir() && e.path().ends_with("docs"))
            .unwrap()
            .path()
            .to_string();
        let selected = select_entries(&manifest, &rel_docs).unwrap();

        let target = dir.path().join("restore-here");
        let opts = RestoreOptions {
            target: RestoreTarget::Directory(target.clone()),
            overwrite: false,
            preserve_existing: false,
        };
        let report = restore_entries(&repo, &selected, &opts).unwrap();
        assert_eq!(report.restored_files.len(), 2);
        assert_eq!(report.bytes_written, content.len() as u64 + 11);

        let restored_big = target.join(&rel_docs).join("big.bin");
        assert_eq!(fs::read(restored_big).unwrap(), content);
        assert_eq!(
            fs::read(target.join(&rel_docs).join("small.txt")).unwrap(),
            b"hello world"
        );
    }

    #[test]
    fn refuses_overwrite_without_flag_and_preserves_when_requested() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"original").unwrap();

        let (repo, manifest) = backup_into_repo(&dir, &src);
        let rel = manifest
            .entries
            .iter()
            .find(|e| e.path().ends_with("a.txt"))
            .unwrap()
            .path()
            .to_string();

        let target = dir.path().join("target");
        let dest = target.join(&rel);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, b"current version").unwrap();

        let selected = select_entries(&manifest, &rel).unwrap();
        let opts_no_overwrite = RestoreOptions {
            target: RestoreTarget::Directory(target.clone()),
            overwrite: false,
            preserve_existing: true,
        };
        assert!(matches!(
            restore_entries(&repo, &selected, &opts_no_overwrite),
            Err(Error::Conflict(_))
        ));
        assert_eq!(fs::read(&dest).unwrap(), b"current version");

        let opts = RestoreOptions {
            target: RestoreTarget::Directory(target.clone()),
            overwrite: true,
            preserve_existing: true,
        };
        let report = restore_entries(&repo, &selected, &opts).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"original");
        assert_eq!(report.backups_created.len(), 1);
        assert!(report.pending_reboot.is_empty());
        let backup = PathBuf::from(&report.backups_created[0]);
        assert_eq!(fs::read(backup).unwrap(), b"current version");
    }

    #[test]
    fn corrupt_block_aborts_before_replacing_target() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"backup content").unwrap();
        let (repo, manifest) = backup_into_repo(&dir, &src);
        let rel = manifest
            .entries
            .iter()
            .find(|e| e.path().ends_with("a.txt"))
            .unwrap()
            .path()
            .to_string();
        let selected = select_entries(&manifest, &rel).unwrap();

        // Corrupt every stored block.
        for sub in fs::read_dir(repo.root().join("blocks")).unwrap() {
            for f in fs::read_dir(sub.unwrap().path()).unwrap() {
                fs::write(f.unwrap().path(), b"corrupt").unwrap();
            }
        }

        let target = dir.path().join("target");
        let dest = target.join(&rel);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, b"keep me").unwrap();
        let opts = RestoreOptions {
            target: RestoreTarget::Directory(target),
            overwrite: true,
            preserve_existing: false,
        };
        assert!(restore_entries(&repo, &selected, &opts).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"keep me");
        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(dest.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".ironvault-tmp-")
            })
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn rejects_symlinked_parent_escape() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"data").unwrap();
        let (repo, manifest) = backup_into_repo(&dir, &src);
        let rel = manifest
            .entries
            .iter()
            .find(|e| e.path().ends_with("a.txt"))
            .unwrap()
            .path()
            .to_string();
        let selected = select_entries(&manifest, &rel).unwrap();

        let target = dir.path().join("target");
        fs::create_dir_all(&target).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        #[cfg(unix)]
        {
            // Replace the intermediate snapshot directory with a symlink that
            // points outside the restore target.
            let parent_rel = rel.rsplit_once('/').unwrap().0;
            let parent_in_target = target.join(parent_rel);
            fs::create_dir_all(parent_in_target.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside, &parent_in_target).unwrap();
        }
        let opts = RestoreOptions {
            target: RestoreTarget::Directory(target),
            overwrite: true,
            preserve_existing: false,
        };
        #[cfg(unix)]
        assert!(matches!(
            restore_entries(&repo, &selected, &opts),
            Err(Error::UnsafePath(_))
        ));
        #[cfg(unix)]
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
    }

    #[test]
    fn select_entries_includes_children_and_rejects_missing() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/a.txt"), b"a").unwrap();
        let (_repo, manifest) = backup_into_repo(&dir, &src);
        let dir_rel = manifest
            .entries
            .iter()
            .find(|e| e.is_dir() && e.path().ends_with("docs"))
            .unwrap()
            .path()
            .to_string();
        let selected = select_entries(&manifest, &dir_rel).unwrap();
        assert_eq!(selected.len(), 3);
        assert!(select_entries(&manifest, "no/such/path").is_err());
    }
}

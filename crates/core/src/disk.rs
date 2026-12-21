//! Raw block-device / disk-image backup and restore support.
//!
//! Disk images are stored as `DiskImage` manifest entries whose content is
//! chunked into content-addressed blocks exactly like regular files. The
//! whole-disk image restores the partition table, boot sectors, and
//! filesystems; partition metadata recorded from Linux sysfs also allows
//! restoring a single partition's byte range from a whole-disk image.
//! On Windows, raw physical drives (`\\.\PhysicalDriveN`) are supported as
//! whole-disk backup sources using sector-aligned reads; partition metadata
//! probing and Linux live-recovery restore targets are primary workflows.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
#[cfg(windows)]
use std::io::BufReader;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::backup::{BackupStats, BlockSink, FileError};
use crate::chunk::chunk_reader;
use crate::error::{Error, Result};
use crate::hash::{sha256_hex, ContentHasher};
use crate::manifest::{
    validate_snapshot_path, BlockRef, Entry, Manifest, ManifestDraft, PartitionRef, SnapshotStatus,
    FORMAT_VERSION,
};
use crate::restore::BlockReader;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionProbe {
    pub name: String,
    pub start_sector: u64,
    pub sector_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskProbe {
    pub device_name: String,
    pub path: String,
    pub size_bytes: u64,
    pub sector_size: u32,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub is_block_device: bool,
    pub partitions: Vec<PartitionProbe>,
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_u64(path: &Path) -> Option<u64> {
    read_trimmed(path).and_then(|s| s.parse().ok())
}

/// Recognize Windows raw physical drive paths such as `\\.\PhysicalDrive0`
/// or `\\?\PhysicalDrive0`, returning a canonical device name.
#[cfg_attr(not(windows), allow(dead_code))]
fn physical_drive_name(path: &Path) -> Option<String> {
    let text = path.to_string_lossy().replace('/', "\\");
    let lower = text.to_ascii_lowercase();
    let suffix = lower
        .strip_prefix(r"\\.\physicaldrive")
        .or_else(|| lower.strip_prefix(r"\\?\physicaldrive"))?;
    if suffix.is_empty() || !suffix.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(format!("PhysicalDrive{suffix}"))
}

#[cfg(windows)]
mod win_raw {
    use std::fs::File;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct GetLengthInformation {
        length: i64,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            h_device: *mut std::ffi::c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *mut std::ffi::c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut std::ffi::c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }

    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;

    pub fn device_length(file: &File) -> Option<u64> {
        let mut info = GetLengthInformation { length: 0 };
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle() as *mut std::ffi::c_void,
                IOCTL_DISK_GET_LENGTH_INFO,
                std::ptr::null_mut(),
                0,
                &mut info as *mut GetLengthInformation as *mut std::ffi::c_void,
                std::mem::size_of::<GetLengthInformation>() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 && info.length > 0 {
            Some(info.length as u64)
        } else {
            None
        }
    }
}

#[cfg(windows)]
fn raw_device_size(path: &Path) -> Option<u64> {
    let mut file = OpenOptions::new().read(true).open(path).ok()?;
    if let Some(len) = win_raw::device_length(&file) {
        return Some(len);
    }
    file.seek(SeekFrom::End(0)).ok().filter(|len| *len > 0)
}

fn is_block_device_path(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        fs::metadata(path)
            .map(|m| m.file_type().is_block_device())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        physical_drive_name(path).is_some()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        false
    }
}

/// Open a disk source for sequential reading. Windows raw physical drives only
/// accept sector-aligned read offsets/lengths, so wrap them in a 1 MiB
/// `BufReader` (capacity is a multiple of 512) to issue aligned underlying
/// reads while presenting an arbitrary byte stream to the CDC chunker.
fn open_disk_reader(path: &Path, size_bytes: u64) -> std::io::Result<Box<dyn Read>> {
    let file = File::open(path)?;
    #[cfg(windows)]
    if physical_drive_name(path).is_some() {
        // Limit to the probed device size: Windows raw-device reads past the
        // end can fail with ERROR_SECTOR_NOT_FOUND instead of returning EOF.
        let limited = Read::take(file, size_bytes);
        return Ok(Box::new(BufReader::with_capacity(1024 * 1024, limited)));
    }
    #[cfg(not(windows))]
    let _ = size_bytes;
    Ok(Box::new(file))
}

/// Probe a block device or regular image file.
pub fn probe_disk(path: &Path) -> Result<DiskProbe> {
    #[cfg(windows)]
    if let Some(device_name) = physical_drive_name(path) {
        let size_bytes = raw_device_size(path).ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "cannot open/read Windows raw device {} (run elevated as Administrator)",
                    path.display()
                ),
            ))
        })?;
        return Ok(DiskProbe {
            device_name,
            path: path.display().to_string(),
            size_bytes,
            sector_size: 512,
            model: None,
            serial: None,
            is_block_device: true,
            partitions: Vec::new(),
        });
    }
    let meta = fs::metadata(path).map_err(|e| {
        Error::Io(std::io::Error::new(
            e.kind(),
            format!("cannot access disk/device {}: {e}", path.display()),
        ))
    })?;
    let device_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::InvalidPath(format!("invalid device path {}", path.display())))?
        .to_string();
    #[cfg(unix)]
    let is_block_device = {
        use std::os::unix::fs::FileTypeExt;
        meta.file_type().is_block_device()
    };
    #[cfg(not(unix))]
    let is_block_device = false;

    if !is_block_device && !meta.is_file() {
        return Err(Error::Unsupported(format!(
            "{} is not a block device or regular image file",
            path.display()
        )));
    }

    if is_block_device {
        let sys = PathBuf::from("/sys/class/block").join(&device_name);
        let sector_size = parse_u64(&sys.join("queue/logical_block_size"))
            .unwrap_or(512)
            .clamp(512, 65536) as u32;
        let size_bytes = parse_u64(&sys.join("size"))
            .map(|sectors| sectors.saturating_mul(512))
            .or_else(|| {
                File::open(path)
                    .ok()
                    .and_then(|mut f| f.seek(SeekFrom::End(0)).ok())
            })
            .unwrap_or(0);
        if size_bytes == 0 {
            return Err(Error::Conflict(format!(
                "cannot determine size of block device {}",
                path.display()
            )));
        }
        let device_dir = sys.join("device");
        let model = read_trimmed(&device_dir.join("model"));
        let serial =
            read_trimmed(&device_dir.join("serial")).or_else(|| read_trimmed(&sys.join("serial")));
        let mut partitions = Vec::new();
        if let Ok(entries) = fs::read_dir(&sys) {
            for entry in entries.flatten() {
                let pname = entry.file_name().to_string_lossy().to_string();
                let pdir = entry.path();
                if !pdir.join("partition").is_file() {
                    continue;
                }
                let start_sector = parse_u64(&pdir.join("start")).unwrap_or(0);
                let sector_count = parse_u64(&pdir.join("size")).unwrap_or(0);
                let number = parse_u64(&pdir.join("partition")).map(|n| n as u32);
                partitions.push(PartitionProbe {
                    name: pname,
                    start_sector,
                    sector_count,
                    number,
                });
            }
        }
        partitions.sort_by_key(|p| p.start_sector);
        Ok(DiskProbe {
            device_name,
            path: path.display().to_string(),
            size_bytes,
            sector_size,
            model,
            serial,
            is_block_device,
            partitions,
        })
    } else {
        Ok(DiskProbe {
            device_name,
            path: path.display().to_string(),
            size_bytes: meta.len(),
            sector_size: 512,
            model: None,
            serial: None,
            is_block_device: false,
            partitions: Vec::new(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct DiskBackupOutcome {
    pub draft: ManifestDraft,
    pub errors: Vec<FileError>,
    pub stats: BackupStats,
}

fn unique_snapshot_path(paths: &mut Vec<String>, base: &str) -> String {
    let mut candidate = base.to_string();
    let mut counter = 1u32;
    while paths.iter().any(|p| p == &candidate) {
        counter += 1;
        candidate = format!("{base}-{counter}");
    }
    validate_snapshot_path(&candidate).expect("generated snapshot path must be valid");
    paths.push(candidate.clone());
    candidate
}

/// Back up one or more raw disks/devices into a manifest draft.
pub fn run_disk_backup(
    sink: &dyn BlockSink,
    agent_id: &str,
    job: &str,
    devices: &[PathBuf],
) -> Result<DiskBackupOutcome> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut errors: Vec<FileError> = Vec::new();
    let mut stats = BackupStats::default();
    let mut used_paths: Vec<String> = Vec::new();
    let mut known_blocks: HashSet<String> = HashSet::new();

    if devices.is_empty() {
        return Err(Error::Config(
            "backup-disk requires at least one --device".to_string(),
        ));
    }

    for device in devices {
        let probe = match probe_disk(device) {
            Ok(p) => p,
            Err(e) => {
                errors.push(FileError {
                    path: device.display().to_string(),
                    message: e.to_string(),
                });
                continue;
            }
        };
        let base_path = format!("disks/{}", probe.device_name);
        let snapshot_path = unique_snapshot_path(&mut used_paths, &base_path);
        let file = match open_disk_reader(device, probe.size_bytes) {
            Ok(f) => f,
            Err(e) => {
                errors.push(FileError {
                    path: snapshot_path,
                    message: format!("cannot open device {}: {e}", device.display()),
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
        let mut chunker = chunk_reader(file);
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
        if total != probe.size_bytes {
            errors.push(FileError {
                path: snapshot_path,
                message: format!(
                    "device size changed while reading ({} != {})",
                    probe.size_bytes, total
                ),
            });
            continue;
        }
        stats.disk_images += 1;
        stats.bytes += total;
        stats.blocks_new += new_blocks;
        stats.blocks_reused += reused_blocks;
        entries.push(Entry::DiskImage {
            path: snapshot_path,
            device: probe.path.clone(),
            size: total,
            content_hash: hasher.finalize_hex(),
            blocks,
            sector_size: Some(probe.sector_size),
            model: probe.model.clone(),
            serial: probe.serial.clone(),
            partitions: probe
                .partitions
                .iter()
                .map(|p| PartitionRef {
                    name: p.name.clone(),
                    start_sector: p.start_sector,
                    sector_count: p.sector_count,
                    number: p.number,
                })
                .collect(),
        });
    }

    if entries.is_empty() {
        let details = errors
            .iter()
            .map(|e| format!("{}: {}", e.path, e.message))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(Error::Conflict(format!(
            "disk backup produced no entries; refusing to commit an empty snapshot ({details})"
        )));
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
    Ok(DiskBackupOutcome {
        draft,
        errors,
        stats,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskRestoreReport {
    pub snapshot_id: String,
    pub entry_path: String,
    pub target: String,
    pub partition: Option<String>,
    pub bytes_written: u64,
    pub verified_blocks: u64,
}

/// Write a disk image (whole disk or one recorded partition) from a snapshot
/// to a target block device or regular file. Block hashes and the whole-image
/// content hash are verified while streaming.
pub fn restore_disk_image(
    reader: &dyn BlockReader,
    manifest: &Manifest,
    path: &str,
    target: &Path,
    partition: Option<&str>,
) -> Result<DiskRestoreReport> {
    let entry = manifest
        .find(path)
        .ok_or_else(|| Error::InvalidPath(format!("path not found in snapshot: {path}")))?;
    let (size, content_hash, blocks, sector_size, partitions) = match entry {
        Entry::DiskImage {
            size,
            content_hash,
            blocks,
            sector_size,
            partitions,
            ..
        } => (
            *size,
            content_hash.clone(),
            blocks,
            sector_size.unwrap_or(512),
            partitions,
        ),
        _ => {
            return Err(Error::InvalidPath(format!(
                "snapshot entry {path} is not a disk image"
            )))
        }
    };
    if sector_size == 0 {
        return Err(Error::InvalidManifest(
            "invalid disk sector size".to_string(),
        ));
    }
    let (range_start, range_len) = match partition {
        None => (0u64, size),
        Some(name) => {
            let part = partitions.iter().find(|p| p.name == name).ok_or_else(|| {
                Error::InvalidPath(format!(
                    "partition {name:?} is not recorded in disk image {path}"
                ))
            })?;
            let start = part
                .start_sector
                .checked_mul(u64::from(sector_size))
                .ok_or_else(|| Error::InvalidManifest("partition offset overflow".to_string()))?;
            let len = part
                .sector_count
                .checked_mul(u64::from(sector_size))
                .ok_or_else(|| Error::InvalidManifest("partition size overflow".to_string()))?;
            if start.checked_add(len).is_none_or(|end| end > size) {
                return Err(Error::InvalidManifest(
                    "partition extends past end of disk image".to_string(),
                ));
            }
            (start, len)
        }
    };

    let target_is_block = is_block_device_path(target);

    if target_is_block {
        let target_size = probe_disk(target).map(|p| p.size_bytes).unwrap_or(0);
        if target_size < range_len {
            return Err(Error::Conflict(format!(
                "target {} is too small ({} bytes) for {} byte restore",
                target.display(),
                target_size,
                range_len
            )));
        }
        let mut out = OpenOptions::new().write(true).open(target)?;
        out.seek(SeekFrom::Start(0))?;
        let bytes = stream_image(
            reader,
            blocks,
            size,
            &content_hash,
            &mut out,
            range_start,
            range_len,
        )?;
        out.sync_all()?;
        Ok(DiskRestoreReport {
            snapshot_id: manifest.snapshot_id.clone(),
            entry_path: path.to_string(),
            target: target.display().to_string(),
            partition: partition.map(|s| s.to_string()),
            bytes_written: bytes.0,
            verified_blocks: bytes.1,
        })
    } else {
        // Regular file target: write a temporary file next to the target and
        // atomically replace on success.
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(".ironvault-disk-{}.tmp", random_hex(6)));
        let result = (|| -> Result<(u64, u64)> {
            let mut out = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            let res = stream_image(
                reader,
                blocks,
                size,
                &content_hash,
                &mut out,
                range_start,
                range_len,
            )?;
            out.sync_all()?;
            Ok(res)
        })();
        match result {
            Ok((bytes, verified)) => {
                fs::rename(&tmp, target)?;
                if let Ok(dir) = File::open(parent) {
                    let _ = dir.sync_all();
                }
                Ok(DiskRestoreReport {
                    snapshot_id: manifest.snapshot_id.clone(),
                    entry_path: path.to_string(),
                    target: target.display().to_string(),
                    partition: partition.map(|s| s.to_string()),
                    bytes_written: bytes,
                    verified_blocks: verified,
                })
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(e)
            }
        }
    }
}

fn stream_image(
    reader: &dyn BlockReader,
    blocks: &[BlockRef],
    image_size: u64,
    expected_hash: &str,
    out: &mut File,
    range_start: u64,
    range_len: u64,
) -> Result<(u64, u64)> {
    let range_end = range_start + range_len;
    let mut pos: u64 = 0;
    let mut written: u64 = 0;
    let mut verified: u64 = 0;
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
                what: format!("block {}", block.hash),
                expected: block.hash.clone(),
                actual,
            });
        }
        verified += 1;
        hasher.update(&data);
        let block_start = pos;
        let block_end = pos + block.size;
        let overlap_start = block_start.max(range_start);
        let overlap_end = block_end.min(range_end);
        if overlap_start < overlap_end {
            let from = (overlap_start - block_start) as usize;
            let to = (overlap_end - block_start) as usize;
            out.write_all(&data[from..to])?;
            written += overlap_end - overlap_start;
        }
        pos = block_end;
    }
    if pos != image_size {
        return Err(Error::HashMismatch {
            what: "disk image size".to_string(),
            expected: image_size.to_string(),
            actual: pos.to_string(),
        });
    }
    let actual_hash = hasher.finalize_hex();
    if actual_hash != expected_hash {
        return Err(Error::HashMismatch {
            what: "disk image content".to_string(),
            expected: expected_hash.to_string(),
            actual: actual_hash,
        });
    }
    if written != range_len {
        return Err(Error::HashMismatch {
            what: "restored disk range size".to_string(),
            expected: range_len.to_string(),
            actual: written.to_string(),
        });
    }
    Ok((written, verified))
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

/// Compute a human-readable identity and confirmation token for a restore
/// target. The token must be passed back exactly on the command line before a
/// destructive disk restore proceeds.
pub fn disk_target_identity(target: &Path) -> Result<(String, String)> {
    let canonical = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let probe = probe_disk(target)?;
    let description = format!(
        "path={} size_bytes={} sector_size={} model={} serial={} block_device={}",
        canonical.display(),
        probe.size_bytes,
        probe.sector_size,
        probe.model.as_deref().unwrap_or("-"),
        probe.serial.as_deref().unwrap_or("-"),
        probe.is_block_device
    );
    let token = sha256_hex(description.as_bytes());
    Ok((description, token[..16].to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::{run_backup, BackupRequest};
    use crate::store::Repository;

    fn pseudo(len: usize, seed: u8) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ u64::from(seed);
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.push((state & 0xff) as u8);
        }
        out
    }

    #[test]
    fn disk_backup_and_whole_restore_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::open(dir.path().join("repo")).unwrap();
        let disk = dir.path().join("sda.img");
        let data = pseudo(400_000, 1);
        fs::write(&disk, &data).unwrap();
        let outcome =
            run_disk_backup(&repo, "agent", "disks", std::slice::from_ref(&disk)).unwrap();
        assert_eq!(outcome.draft.status, SnapshotStatus::Complete);
        assert_eq!(outcome.stats.disk_images, 1);
        let manifest = repo.commit(outcome.draft).unwrap();
        let path = manifest
            .entries
            .iter()
            .find(|e| e.is_disk_image())
            .unwrap()
            .path()
            .to_string();
        let target = dir.path().join("restored.img");
        let report = restore_disk_image(&repo, &manifest, &path, &target, None).unwrap();
        assert_eq!(report.bytes_written, data.len() as u64);
        assert_eq!(fs::read(&target).unwrap(), data);
        assert!(repo.verify_referenced_blocks().unwrap().is_empty());
    }

    #[test]
    fn partition_range_restore_writes_only_selected_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::open(dir.path().join("repo")).unwrap();
        let disk = dir.path().join("sda.img");
        let mut data = pseudo(2048 * 4, 3);
        data[2048..2048 + 300].fill(0xAB);
        fs::write(&disk, &data).unwrap();
        let sink_outcome = run_disk_backup(&repo, "agent", "disks", &[disk]).unwrap();
        let mut draft = sink_outcome.draft;
        if let Entry::DiskImage {
            sector_size,
            partitions,
            ..
        } = &mut draft.entries[0]
        {
            *sector_size = Some(512);
            partitions.push(PartitionRef {
                name: "sda1".to_string(),
                start_sector: 4,
                sector_count: 2,
                number: Some(1),
            });
        }
        let manifest = repo.commit(draft).unwrap();
        let path = manifest.entries[0].path().to_string();
        let target = dir.path().join("part.img");
        let report = restore_disk_image(&repo, &manifest, &path, &target, Some("sda1")).unwrap();
        assert_eq!(report.bytes_written, 1024);
        let restored = fs::read(&target).unwrap();
        assert_eq!(restored, &data[2048..2048 + 1024]);
    }

    #[test]
    fn corrupt_block_prevents_disk_restore() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::open(dir.path().join("repo")).unwrap();
        let disk = dir.path().join("sda.img");
        fs::write(&disk, pseudo(200_000, 9)).unwrap();
        let outcome = run_disk_backup(&repo, "agent", "disks", &[disk]).unwrap();
        let manifest = repo.commit(outcome.draft).unwrap();
        let path = manifest.entries[0].path().to_string();
        for sub in fs::read_dir(repo.root().join("blocks")).unwrap() {
            for f in fs::read_dir(sub.unwrap().path()).unwrap() {
                fs::write(f.unwrap().path(), b"corrupt").unwrap();
            }
        }
        let target = dir.path().join("restored.img");
        assert!(restore_disk_image(&repo, &manifest, &path, &target, None).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn disk_entries_are_not_restored_as_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::open(dir.path().join("repo")).unwrap();
        let disk = dir.path().join("sda.img");
        fs::write(&disk, pseudo(100_000, 4)).unwrap();
        let outcome = run_disk_backup(&repo, "agent", "disks", &[disk]).unwrap();
        let manifest = repo.commit(outcome.draft).unwrap();
        let path = manifest.entries[0].path().to_string();
        let selected = crate::restore::select_entries(&manifest, &path).unwrap();
        let opts = crate::restore::RestoreOptions {
            target: crate::restore::RestoreTarget::Directory(dir.path().join("out")),
            overwrite: false,
            preserve_existing: true,
        };
        assert!(matches!(
            crate::restore::restore_entries(&repo, &selected, &opts),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn identity_token_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("target.img");
        fs::write(&disk, vec![0u8; 4096]).unwrap();
        let (desc, token) = disk_target_identity(&disk).unwrap();
        assert!(desc.contains("size_bytes=4096"));
        assert_eq!(token.len(), 16);
        let (_, token2) = disk_target_identity(&disk).unwrap();
        assert_eq!(token, token2);
    }

    #[test]
    fn regular_file_backup_still_works() {
        // Ensure unrelated file backups remain untouched by disk support.
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::open(dir.path().join("repo")).unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"hi").unwrap();
        let req = BackupRequest {
            agent_id: "a",
            job: "j",
            sources: std::slice::from_ref(&src),
            excludes: &[],
        };
        let out = run_backup(&repo, &req).unwrap();
        repo.commit(out.draft).unwrap();
    }

    #[test]
    fn recognizes_windows_physical_drive_paths() {
        assert_eq!(
            physical_drive_name(Path::new(r"\\.\PhysicalDrive0")),
            Some("PhysicalDrive0".to_string())
        );
        assert_eq!(
            physical_drive_name(Path::new(r"\\?\PhysicalDrive12")),
            Some("PhysicalDrive12".to_string())
        );
        assert_eq!(physical_drive_name(Path::new(r"\\.\PhysicalDriveX")), None);
        assert_eq!(physical_drive_name(Path::new("/dev/sda")), None);
    }
}

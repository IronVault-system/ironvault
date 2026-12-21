//! IronVault Live Recovery CLI.
//!
//! Designed to run from the bootable Linux recovery environment (or any
//! read-only recovery credential on a running Linux system). It reuses the
//! shared core snapshot format, integrity verification, and restore engine;
//! it does not contain a separate restore implementation.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context};
use clap::{Parser, Subcommand};
use ironvault_client::{RemoteClient, SnapshotBlockReader};
use ironvault_core::config::Secret;
use ironvault_core::diff::{diff_files, DiffOutcome};
use ironvault_core::disk::{disk_target_identity, probe_disk, restore_disk_image};
use ironvault_core::manifest::{validate_snapshot_path, Entry};
use ironvault_core::restore::{restore_entries, select_entries, RestoreOptions, RestoreTarget};
use serde::{Deserialize, Serialize};

const EXIT_OK: u8 = 0;
const EXIT_FAILURE: u8 = 1;
const EXIT_CONFIG: u8 = 3;

#[derive(Parser, Debug)]
#[command(
    name = "ironvault-recovery",
    version,
    about = "IronVault Live Recovery environment tool (read-only server access)"
)]
struct Cli {
    /// Path to the recovery TOML configuration file.
    #[arg(short, long, default_value = "/etc/ironvault/recovery.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Validate the recovery configuration file.
    ValidateConfig,
    /// List snapshots visible to the recovery credential.
    History {
        #[arg(long)]
        job: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Browse entries in a snapshot.
    Browse {
        snapshot_id: String,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Compare a text-like file between two snapshot versions.
    Diff {
        older_snapshot: String,
        newer_snapshot: String,
        path: String,
    },
    /// Restore snapshot content into an existing target directory (normally a
    /// mounted target filesystem). Requires --to and, unless
    /// --allow-unmounted-target is given, requires --to to be a mount point.
    Restore {
        snapshot_id: String,
        path: String,
        /// Existing directory (mount point) to restore into. Snapshot-relative
        /// paths are reconstructed beneath it.
        #[arg(long)]
        to: PathBuf,
        /// Allow restoring into a directory that is not a mount point
        /// (intended for testing or restoring to a regular filesystem).
        #[arg(long)]
        allow_unmounted_target: bool,
        /// Allow replacing existing files/symlinks at the destination.
        #[arg(long)]
        overwrite: bool,
        /// Do not preserve the existing version before replacing it.
        #[arg(long)]
        no_preserve: bool,
    },
    /// List local block disks and partitions (read-only discovery).
    Disks {
        #[arg(long)]
        json: bool,
    },
    /// Write a whole-disk or partition image from a snapshot to a target disk
    /// or image file. Requires --confirm from --plan and clearly identified
    /// target hardware. Destructive: the target contents are overwritten.
    RestoreDisk {
        snapshot_id: String,
        /// Snapshot disk-image entry path (e.g. disks/sda).
        path: String,
        /// Target block device (or regular file with --allow-file-target).
        #[arg(long)]
        to: PathBuf,
        /// Restore only this recorded partition from a whole-disk image.
        #[arg(long)]
        partition: Option<String>,
        /// Print target identity and required confirmation code without writing.
        #[arg(long)]
        plan: bool,
        /// Exact confirmation code printed by --plan.
        #[arg(long)]
        confirm: Option<String>,
        /// Allow writing to a regular file target (testing/demo only).
        #[arg(long)]
        allow_file_target: bool,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryConfig {
    config_version: u32,
    recovery: RecoverySettings,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoverySettings {
    server_url: String,
    #[serde(default)]
    ca_cert: Option<PathBuf>,
    #[serde(default)]
    token: Option<Secret>,
    #[serde(default)]
    token_file: Option<PathBuf>,
    #[serde(default)]
    client_cert_file: Option<PathBuf>,
    #[serde(default)]
    client_key_file: Option<PathBuf>,
}

impl RecoveryConfig {
    fn validate(&self) -> anyhow::Result<()> {
        if self.config_version != 1 {
            bail!(
                "unsupported recovery config_version {} (expected 1)",
                self.config_version
            );
        }
        if !self.recovery.server_url.starts_with("https://") {
            bail!("recovery.server_url must use https:// (TLS is required)");
        }
        if self.recovery.token.is_some() == self.recovery.token_file.is_some() {
            bail!("exactly one of recovery.token or recovery.token_file is required");
        }
        if let Some(token) = &self.recovery.token {
            if token.expose().trim().is_empty() {
                bail!("recovery.token must not be empty");
            }
        }
        if self.recovery.client_cert_file.is_some() != self.recovery.client_key_file.is_some() {
            bail!("recovery.client_cert_file and recovery.client_key_file must be configured together");
        }
        Ok(())
    }

    fn resolve_token(&self) -> anyhow::Result<String> {
        match (&self.recovery.token, &self.recovery.token_file) {
            (Some(t), None) => Ok(t.expose().trim().to_string()),
            (None, Some(path)) => {
                let raw = fs::read_to_string(path)
                    .with_context(|| format!("reading token_file {}", path.display()))?;
                let token = raw.trim().to_string();
                if token.is_empty() {
                    bail!("token_file {} is empty", path.display());
                }
                Ok(token)
            }
            _ => bail!("exactly one of recovery.token or recovery.token_file is required"),
        }
    }

    fn client(&self) -> anyhow::Result<RemoteClient> {
        let token = self.resolve_token()?;
        RemoteClient::connect_with_client_cert(
            &self.recovery.server_url,
            self.recovery.ca_cert.as_deref(),
            self.recovery.client_cert_file.as_deref(),
            self.recovery.client_key_file.as_deref(),
            &token,
        )
    }
}

fn load_config(path: &Path) -> Result<RecoveryConfig, ExitCode> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("configuration error: cannot read {}: {e}", path.display());
            return Err(ExitCode::from(EXIT_CONFIG));
        }
    };
    let config: RecoveryConfig = match toml::from_str(&text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("configuration error: invalid {}: {e}", path.display());
            return Err(ExitCode::from(EXIT_CONFIG));
        }
    };
    if let Err(e) = config.validate() {
        eprintln!("configuration error: {e}");
        return Err(ExitCode::from(EXIT_CONFIG));
    }
    Ok(config)
}

#[derive(Debug, Serialize)]
struct PartitionInfo {
    name: String,
    path: String,
    size_bytes: u64,
    size_human: String,
}

#[derive(Debug, Serialize)]
struct DiskInfo {
    name: String,
    path: String,
    size_bytes: u64,
    size_human: String,
    model: Option<String>,
    serial: Option<String>,
    vendor: Option<String>,
    removable: bool,
    partitions: Vec<PartitionInfo>,
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

fn sys_block_size_bytes(dir: &Path) -> u64 {
    read_trimmed(&dir.join("size"))
        .and_then(|s| s.parse::<u64>().ok())
        .map(|sectors| sectors.saturating_mul(512))
        .unwrap_or(0)
}

fn discover_disks() -> anyhow::Result<Vec<DiskInfo>> {
    let sys_block = Path::new("/sys/block");
    if !sys_block.is_dir() {
        bail!("/sys/block is not available; disk discovery requires Linux sysfs");
    }
    let mut disks = Vec::new();
    for entry in fs::read_dir(sys_block)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        // Exclude virtual/memory block devices that are not recovery targets.
        if name.starts_with("loop")
            || name.starts_with("ram")
            || name.starts_with("zram")
            || name.starts_with("dm-")
            || name.starts_with("md")
        {
            continue;
        }
        let dir = entry.path();
        let size_bytes = sys_block_size_bytes(&dir);
        if size_bytes == 0 {
            continue;
        }
        let device_dir = dir.join("device");
        let model = read_trimmed(&device_dir.join("model"));
        let serial =
            read_trimmed(&device_dir.join("serial")).or_else(|| read_trimmed(&dir.join("serial")));
        let vendor = read_trimmed(&device_dir.join("vendor"));
        let removable = read_trimmed(&dir.join("removable"))
            .map(|v| v == "1")
            .unwrap_or(false);
        let mut partitions = Vec::new();
        if let Ok(sub) = fs::read_dir(&dir) {
            for part in sub.flatten() {
                let pname = part.file_name().to_string_lossy().to_string();
                let pdir = part.path();
                if !pdir.join("partition").is_file() {
                    continue;
                }
                let psize = sys_block_size_bytes(&pdir);
                partitions.push(PartitionInfo {
                    path: format!("/dev/{pname}"),
                    name: pname,
                    size_bytes: psize,
                    size_human: human_bytes(psize),
                });
            }
        }
        partitions.sort_by(|a, b| a.name.cmp(&b.name));
        disks.push(DiskInfo {
            path: format!("/dev/{name}"),
            name,
            size_bytes,
            size_human: human_bytes(size_bytes),
            model,
            serial,
            vendor,
            removable,
            partitions,
        });
    }
    disks.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(disks)
}

fn cmd_disks(json: bool) -> ExitCode {
    match discover_disks() {
        Ok(disks) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&disks).unwrap_or_default()
                );
            } else if disks.is_empty() {
                println!("no block disks found under /sys/block");
            } else {
                for disk in &disks {
                    println!(
                        "{}  {}  model={}  serial={}  vendor={}  removable={}",
                        disk.path,
                        disk.size_human,
                        disk.model.as_deref().unwrap_or("-"),
                        disk.serial.as_deref().unwrap_or("-"),
                        disk.vendor.as_deref().unwrap_or("-"),
                        disk.removable
                    );
                    for part in &disk.partitions {
                        println!("  {}  {}", part.path, part.size_human);
                    }
                }
            }
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("disk discovery failed: {e:#}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn cmd_history(config: &RecoveryConfig, job: Option<String>, json: bool) -> ExitCode {
    let client = match config.client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("failed to initialize client: {e:#}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    match client.list_snapshots() {
        Ok(mut snapshots) => {
            if let Some(job) = job {
                snapshots.retain(|s| s.job == job);
            }
            snapshots.sort_by(|a, b| {
                b.created_at
                    .cmp(&a.created_at)
                    .then_with(|| b.snapshot_id.cmp(&a.snapshot_id))
            });
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&snapshots).unwrap_or_default()
                );
            } else if snapshots.is_empty() {
                println!("no snapshots");
            } else {
                println!(
                    "{:<34} {:<28} {:<10} {:<8} {:>7} {:>12}",
                    "SNAPSHOT", "CREATED_AT", "JOB", "STATUS", "FILES", "BYTES"
                );
                for s in snapshots {
                    println!(
                        "{:<34} {:<28} {:<10} {:<8} {:>7} {:>12}",
                        s.snapshot_id,
                        s.created_at,
                        s.job,
                        s.status.as_str(),
                        s.file_count,
                        s.total_bytes
                    );
                }
            }
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("history failed: {e:#}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn cmd_browse(
    config: &RecoveryConfig,
    snapshot_id: String,
    path: Option<String>,
    json: bool,
) -> ExitCode {
    let client = match config.client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("failed to initialize client: {e:#}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let manifest = match client.get_manifest(&snapshot_id) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("browse failed: {e:#}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let prefix = match &path {
        Some(p) => {
            if let Err(e) = validate_snapshot_path(p) {
                eprintln!("invalid path: {e}");
                return ExitCode::from(EXIT_FAILURE);
            }
            Some(p.as_str())
        }
        None => None,
    };
    let entries: Vec<&Entry> = manifest
        .entries
        .iter()
        .filter(|e| match prefix {
            None => true,
            Some(p) => {
                e.path() == p
                    || e.path()
                        .strip_prefix(p)
                        .is_some_and(|rest| rest.starts_with('/'))
            }
        })
        .collect();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&entries).unwrap_or_default()
        );
        return ExitCode::from(EXIT_OK);
    }
    println!(
        "snapshot {} ({}, {}, agent {})",
        manifest.snapshot_id,
        manifest.created_at,
        manifest.status.as_str(),
        manifest.agent_id
    );
    for entry in entries {
        match entry {
            Entry::File {
                path, size, blocks, ..
            } => println!("file     {:>12}  {} ({} blocks)", size, path, blocks.len()),
            Entry::Dir { path, .. } => println!("dir                   {path}/"),
            Entry::Symlink { path, target, .. } => {
                println!("symlink               {path} -> {target}")
            }
            Entry::DiskImage {
                path,
                device,
                size,
                partitions,
                sector_size,
                model,
                serial,
                ..
            } => {
                println!(
                    "disk     {:>12}  {} (source {}; sector_size={}; model={}; serial={}; partitions={})",
                    size,
                    path,
                    device,
                    sector_size.unwrap_or(512),
                    model.as_deref().unwrap_or("-"),
                    serial.as_deref().unwrap_or("-"),
                    partitions.len()
                );
            }
        }
    }
    ExitCode::from(EXIT_OK)
}

fn cmd_diff(
    config: &RecoveryConfig,
    first_snapshot: String,
    second_snapshot: String,
    path: String,
) -> ExitCode {
    if let Err(e) = validate_snapshot_path(&path) {
        eprintln!("invalid path: {e}");
        return ExitCode::from(EXIT_FAILURE);
    }
    let client = match config.client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("failed to initialize client: {e:#}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let (first, second) = match (
        client.get_manifest(&first_snapshot),
        client.get_manifest(&second_snapshot),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("diff failed: {e:#}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let (older, newer) = if first.created_at <= second.created_at {
        (first, second)
    } else {
        eprintln!(
            "note: arguments were not in chronological order; showing {} (older) vs {} (newer)",
            second.snapshot_id, first.snapshot_id
        );
        (second, first)
    };
    let Some(older_entry) = older.find(&path) else {
        eprintln!("path not found in snapshot {}: {path}", older.snapshot_id);
        return ExitCode::from(EXIT_FAILURE);
    };
    let Some(newer_entry) = newer.find(&path) else {
        eprintln!("path not found in snapshot {}: {path}", newer.snapshot_id);
        return ExitCode::from(EXIT_FAILURE);
    };
    let older_reader = SnapshotBlockReader::new(&client, older.snapshot_id.clone());
    let newer_reader = SnapshotBlockReader::new(&client, newer.snapshot_id.clone());
    let older_label = format!(
        "server:{}:{} (older, {})",
        older.snapshot_id, path, older.created_at
    );
    let newer_label = format!(
        "server:{}:{} (newer, {})",
        newer.snapshot_id, path, newer.created_at
    );
    match diff_files(
        older_entry,
        newer_entry,
        &older_reader,
        &newer_reader,
        &older_label,
        &newer_label,
    ) {
        Ok(DiffOutcome::Text {
            unified_diff,
            identical,
        }) => {
            if identical {
                println!("files are identical");
            } else {
                print!("{unified_diff}");
            }
            ExitCode::from(EXIT_OK)
        }
        Ok(DiffOutcome::Structured {
            summary, identical, ..
        }) => {
            if identical {
                println!("documents are identical");
            } else {
                print!("{summary}");
            }
            ExitCode::from(EXIT_OK)
        }
        Ok(DiffOutcome::Unsupported { reason }) => {
            println!("unsupported comparison: {reason}");
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("diff failed: {e}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn is_block_device(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        meta.file_type().is_block_device()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

fn mounted_sources() -> Vec<String> {
    let Ok(mounts) = fs::read_to_string("/proc/mounts") else {
        return Vec::new();
    };
    mounts
        .lines()
        .filter_map(|line| line.split_whitespace().next().map(|s| s.to_string()))
        .collect()
}

fn target_in_use(to: &Path) -> bool {
    if !is_block_device(to) {
        return false;
    }
    let mounted = mounted_sources();
    let canonical = fs::canonicalize(to).unwrap_or_else(|_| to.to_path_buf());
    let target_str = canonical.display().to_string();
    if mounted.iter().any(|m| m == &target_str) {
        return true;
    }
    if let Ok(probe) = probe_disk(to) {
        let parent = canonical
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("/dev"));
        for part in probe.partitions {
            let p = parent.join(&part.name).display().to_string();
            if mounted.iter().any(|m| m == &p) {
                return true;
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn cmd_restore_disk(
    config: &RecoveryConfig,
    snapshot_id: String,
    path: String,
    to: PathBuf,
    partition: Option<String>,
    plan: bool,
    confirm: Option<String>,
    allow_file_target: bool,
) -> ExitCode {
    if let Err(e) = validate_snapshot_path(&path) {
        eprintln!("invalid path: {e}");
        return ExitCode::from(EXIT_FAILURE);
    }
    if !to.exists() {
        eprintln!(
            "restore target must already exist (device node or image file): {}",
            to.display()
        );
        return ExitCode::from(EXIT_FAILURE);
    }
    let (description, token) = match disk_target_identity(&to) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("cannot identify restore target: {e}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let block_target = is_block_device(&to);
    if !block_target && !allow_file_target {
        eprintln!(
            "refusing to write to a regular file without --allow-file-target: {}",
            to.display()
        );
        return ExitCode::from(EXIT_FAILURE);
    }
    if plan {
        println!("Target identity: {description}");
        println!("Required confirmation code: {token}");
        if let Some(part) = &partition {
            println!("Selection: partition {part}");
        } else {
            println!("Selection: whole disk image");
        }
        println!("Re-run with --confirm {token} to write. This overwrites the target contents.");
        return ExitCode::from(EXIT_OK);
    }
    if block_target && target_in_use(&to) {
        eprintln!(
            "refusing to overwrite target {} because it or one of its partitions is mounted; unmount first",
            to.display()
        );
        return ExitCode::from(EXIT_FAILURE);
    }
    let expected = confirm.unwrap_or_default();
    if expected.trim() != token {
        eprintln!(
            "confirmation code mismatch. Run with --plan to display the target identity and required --confirm code."
        );
        return ExitCode::from(EXIT_FAILURE);
    }
    let client = match config.client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("failed to initialize client: {e:#}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let manifest = match client.get_manifest(&snapshot_id) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("restore-disk failed: {e:#}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let reader = SnapshotBlockReader::new(&client, manifest.snapshot_id.clone());
    match restore_disk_image(&reader, &manifest, &path, &to, partition.as_deref()) {
        Ok(report) => {
            println!(
                "disk restore complete: {} bytes written to {} ({} verified blocks, {} partition)",
                report.bytes_written,
                report.target,
                report.verified_blocks,
                report.partition.as_deref().unwrap_or("whole")
            );
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("restore-disk failed: {e}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn is_mount_point(path: &Path) -> bool {
    let Ok(target) = fs::canonicalize(path) else {
        return false;
    };
    let target = target.to_string_lossy();
    let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    for line in mountinfo.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5 {
            continue;
        }
        let mount_point = unescape_mountinfo(fields[4]);
        if mount_point == target {
            return true;
        }
    }
    false
}

fn unescape_mountinfo(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            if let Ok(byte) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 4]).unwrap_or(""), 8)
            {
                out.push(byte as char);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn cmd_restore(
    config: &RecoveryConfig,
    snapshot_id: String,
    path: String,
    to: PathBuf,
    allow_unmounted_target: bool,
    overwrite: bool,
    no_preserve: bool,
) -> ExitCode {
    if !to.exists() || !to.is_dir() {
        eprintln!(
            "restore target must be an existing directory (mount the target filesystem first): {}",
            to.display()
        );
        return ExitCode::from(EXIT_FAILURE);
    }
    if !allow_unmounted_target && !is_mount_point(&to) {
        eprintln!(
            "restore target {} is not a mount point; mount the target filesystem and pass --to <mount-point> (or pass --allow-unmounted-target intentionally)",
            to.display()
        );
        return ExitCode::from(EXIT_FAILURE);
    }
    let client = match config.client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("failed to initialize client: {e:#}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let manifest = match client.get_manifest(&snapshot_id) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("restore failed: {e:#}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let selected = match select_entries(&manifest, &path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("restore failed: {e}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let reader = SnapshotBlockReader::new(&client, manifest.snapshot_id.clone());
    let opts = RestoreOptions {
        target: RestoreTarget::Directory(to.clone()),
        overwrite,
        preserve_existing: !no_preserve,
    };
    match restore_entries(&reader, &selected, &opts) {
        Ok(report) => {
            println!(
                "restored {} file(s), {} directorie(s), {} symlink(s), {} bytes into {}",
                report.restored_files.len(),
                report.restored_directories.len(),
                report.restored_symlinks.len(),
                report.bytes_written,
                to.display()
            );
            for backup in &report.backups_created {
                println!("preserved previous version at {backup}");
            }
            for pending in &report.pending_reboot {
                println!("replacement locked; scheduled to replace on next reboot: {pending}");
            }
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("restore failed: {e}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Command::Disks { json } = &cli.command {
        return cmd_disks(*json);
    }
    let config = match load_config(&cli.config) {
        Ok(c) => c,
        Err(code) => return code,
    };
    match cli.command {
        Command::ValidateConfig => {
            println!(
                "recovery configuration is valid (server {})",
                config.recovery.server_url
            );
            // Ensure the token is readable without printing it.
            if let Err(e) = config.resolve_token() {
                eprintln!("configuration error: {e}");
                return ExitCode::from(EXIT_CONFIG);
            }
            ExitCode::from(EXIT_OK)
        }
        Command::History { job, json } => cmd_history(&config, job, json),
        Command::Browse {
            snapshot_id,
            path,
            json,
        } => cmd_browse(&config, snapshot_id, path, json),
        Command::Diff {
            older_snapshot,
            newer_snapshot,
            path,
        } => cmd_diff(&config, older_snapshot, newer_snapshot, path),
        Command::Restore {
            snapshot_id,
            path,
            to,
            allow_unmounted_target,
            overwrite,
            no_preserve,
        } => cmd_restore(
            &config,
            snapshot_id,
            path,
            to,
            allow_unmounted_target,
            overwrite,
            no_preserve,
        ),
        Command::RestoreDisk {
            snapshot_id,
            path,
            to,
            partition,
            plan,
            confirm,
            allow_file_target,
        } => cmd_restore_disk(
            &config,
            snapshot_id,
            path,
            to,
            partition,
            plan,
            confirm,
            allow_file_target,
        ),
        Command::Disks { .. } => unreachable!(),
    }
}

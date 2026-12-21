//! Shared agent operations used by the CLI agent, Windows GUI, and scheduler
//! integration. No presentation or CLI parsing lives here: user interfaces
//! call these functions instead of reimplementing backup/restore logic.

use std::collections::BTreeMap;
use std::fs as stdfs;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context};
use chrono::Utc;
use fs2::FileExt;
use ironvault_client::{RemoteClient, SnapshotBlockReader};
use ironvault_core::backup::{run_backup_mapped, BackupStats, FileError};
use ironvault_core::config::{AgentConfig, FilesystemSnapshot, JobConfig};
use ironvault_core::diff::{diff_files, DiffOutcome};
use ironvault_core::disk::run_disk_backup;
use ironvault_core::manifest::{validate_snapshot_path, Entry, Manifest, SnapshotSummary};
use ironvault_core::restore::{
    restore_entries, select_entries, RestoreOptions, RestoreReport, RestoreTarget,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};

mod hooks;
mod snapshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Success,
    Partial,
    Failure,
}

impl RunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            RunStatus::Success => "success",
            RunStatus::Partial => "partial",
            RunStatus::Failure => "failure",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub run_id: String,
    pub agent_id: String,
    pub job: String,
    pub started_at: String,
    pub finished_at: String,
    pub status: RunStatus,
    pub snapshot_id: Option<String>,
    pub stats: Option<BackupStats>,
    pub errors: Vec<FileError>,
    pub error: Option<String>,
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

pub fn write_report(state_dir: &Path, report: &RunReport) -> anyhow::Result<()> {
    let runs_dir = state_dir.join("runs");
    fs::create_dir_all(&runs_dir)?;
    let final_path = runs_dir.join(format!("{}.json", report.run_id));
    let tmp_path = runs_dir.join(format!(".{}.json.tmp", report.run_id));
    let bytes = serde_json::to_vec_pretty(report)?;
    fs::write(&tmp_path, bytes)?;
    fs::rename(&tmp_path, &final_path)?;
    Ok(())
}

pub fn read_reports(state_dir: &Path) -> Vec<RunReport> {
    let runs_dir = state_dir.join("runs");
    let mut reports = Vec::new();
    let Ok(dir) = fs::read_dir(&runs_dir) else {
        return reports;
    };
    for entry in dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if let Some(report) = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<RunReport>(&b).ok())
        {
            reports.push(report);
        }
    }
    reports.sort_by(|a, b| a.started_at.cmp(&b.started_at));
    reports
}

/// Latest run report per job, keyed by job name.
pub fn latest_reports(state_dir: &Path) -> BTreeMap<String, RunReport> {
    let mut latest = BTreeMap::new();
    for report in read_reports(state_dir) {
        latest.insert(report.job.clone(), report);
    }
    latest
}

pub fn acquire_job_lock(state_dir: &Path, job: &str) -> anyhow::Result<File> {
    let locks_dir = state_dir.join("locks");
    fs::create_dir_all(&locks_dir)?;
    let lock_path = locks_dir.join(format!("{job}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("opening job lock {}", lock_path.display()))?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(file),
        Err(e) => bail!(
            "job '{job}' is already running (lock {} is held: {e})",
            lock_path.display()
        ),
    }
}

/// Run one backup job: acquire job lock, scan/upload blocks, commit snapshot,
/// and write a local run report. Returns the report regardless of failure.
pub fn run_job(config: &AgentConfig, client: &RemoteClient, job: &JobConfig) -> RunReport {
    let started_at = now_rfc3339();
    let run_id = format!(
        "{}-{}-{}",
        Utc::now().format("%Y%m%dT%H%M%SZ"),
        job.name,
        random_hex(4)
    );
    let mut report = RunReport {
        run_id,
        agent_id: config.agent.id.clone(),
        job: job.name.clone(),
        started_at,
        finished_at: String::new(),
        status: RunStatus::Failure,
        snapshot_id: None,
        stats: None,
        errors: Vec::new(),
        error: None,
    };

    let _lock = match acquire_job_lock(&config.agent.state_dir, &job.name) {
        Ok(f) => f,
        Err(e) => {
            report.error = Some(format!("{e:#}"));
            report.finished_at = now_rfc3339();
            let _ = write_report(&config.agent.state_dir, &report);
            return report;
        }
    };

    let hook_context = hooks::HookContext {
        agent_id: &config.agent.id,
        job: &job.name,
        run_id: &report.run_id,
    };

    // Pre-backup hooks run before any filesystem snapshot/scan. If one fails,
    // still run post-backup hooks for cleanup and abort without committing.
    if let Err(e) = hooks::run_commands("pre_backup", &job.pre_backup, &hook_context) {
        let mut message = format!("{e:#}");
        if let Err(post_err) = hooks::run_commands("post_backup", &job.post_backup, &hook_context) {
            message.push_str(&format!("; post_backup cleanup failed: {post_err:#}"));
        }
        report.error = Some(message);
        report.finished_at = now_rfc3339();
        let _ = write_report(&config.agent.state_dir, &report);
        return report;
    }

    #[allow(unused_mut)]
    let mut mappings: Vec<(PathBuf, PathBuf)> = job
        .paths
        .iter()
        .map(|path| (path.clone(), path.clone()))
        .collect();

    // Native filesystem snapshot providers (ZFS/Btrfs/LVM on Unix).
    let mut snapshot_guard: Option<snapshot::SnapshotGuard> = None;
    if job.filesystem_snapshot != FilesystemSnapshot::None {
        match snapshot::prepare_snapshot(job, &report.run_id) {
            Ok(guard) => {
                mappings = guard.mappings().to_vec();
                snapshot_guard = Some(guard);
            }
            Err(e) => {
                let mut message = format!("filesystem snapshot failed: {e:#}");
                if let Err(post_err) =
                    hooks::run_commands("post_backup", &job.post_backup, &hook_context)
                {
                    message.push_str(&format!("; post_backup cleanup failed: {post_err:#}"));
                }
                report.error = Some(message);
                report.finished_at = now_rfc3339();
                let _ = write_report(&config.agent.state_dir, &report);
                return report;
            }
        }
    }

    #[cfg(windows)]
    let vss_guard = if job.use_vss {
        match vss::create_shadow_sources(&job.paths) {
            Ok((mapped, guard)) => {
                mappings = mapped;
                Some(guard)
            }
            Err(e) => {
                let mut message = format!(
                    "VSS snapshot creation failed (job.use_vss requires an elevated process with Volume Shadow Copy service available): {e}"
                );
                if let Err(post_err) =
                    hooks::run_commands("post_backup", &job.post_backup, &hook_context)
                {
                    message.push_str(&format!("; post_backup cleanup failed: {post_err:#}"));
                }
                report.error = Some(message);
                report.finished_at = now_rfc3339();
                let _ = write_report(&config.agent.state_dir, &report);
                return report;
            }
        }
    } else {
        None
    };
    #[cfg(not(windows))]
    let _ = job.use_vss;

    let outcome = run_backup_mapped(client, &config.agent.id, &job.name, &mappings, &job.exclude);

    // Release consistency resources before post hooks (for example to
    // unquiesce an application) and before committing metadata.
    #[cfg(windows)]
    drop(vss_guard);
    let mut cleanup_errors: Vec<String> = Vec::new();
    if let Some(guard) = snapshot_guard.take() {
        if let Err(e) = guard.cleanup() {
            cleanup_errors.push(format!("filesystem snapshot cleanup failed: {e:#}"));
        }
    }
    if let Err(e) = hooks::run_commands("post_backup", &job.post_backup, &hook_context) {
        cleanup_errors.push(format!("{e:#}"));
    }

    match outcome {
        Err(e) => {
            let mut message = e.to_string();
            if !cleanup_errors.is_empty() {
                message.push_str(&format!("; {}", cleanup_errors.join("; ")));
            }
            report.error = Some(message);
        }
        Ok(outcome) => {
            report.stats = Some(outcome.stats.clone());
            report.errors = outcome.errors.clone();
            match client.commit(&outcome.draft) {
                Err(e) => {
                    let mut message = format!("snapshot commit failed: {e:#}");
                    if !cleanup_errors.is_empty() {
                        message.push_str(&format!("; {}", cleanup_errors.join("; ")));
                    }
                    report.error = Some(message);
                }
                Ok(manifest) => {
                    report.snapshot_id = Some(manifest.snapshot_id);
                    report.status = if outcome.errors.is_empty() && cleanup_errors.is_empty() {
                        RunStatus::Success
                    } else {
                        RunStatus::Partial
                    };
                    if !cleanup_errors.is_empty() {
                        report.error = Some(cleanup_errors.join("; "));
                    }
                }
            }
        }
    }
    report.finished_at = now_rfc3339();
    if let Err(w) = write_report(&config.agent.state_dir, &report) {
        // Preserve the primary outcome; surface report-write failure in error.
        if report.error.is_none() {
            report.error = Some(format!("failed to write run report: {w}"));
        }
    }
    report
}

/// Run one raw-disk backup job for the given devices, using the same lock,
/// commit, and run-report flow as regular file backups.
pub fn run_disk_job(
    config: &AgentConfig,
    client: &RemoteClient,
    job_name: &str,
    devices: &[std::path::PathBuf],
) -> RunReport {
    let started_at = now_rfc3339();
    let run_id = format!(
        "{}-{}-{}",
        Utc::now().format("%Y%m%dT%H%M%SZ"),
        job_name,
        random_hex(4)
    );
    let mut report = RunReport {
        run_id,
        agent_id: config.agent.id.clone(),
        job: job_name.to_string(),
        started_at,
        finished_at: String::new(),
        status: RunStatus::Failure,
        snapshot_id: None,
        stats: None,
        errors: Vec::new(),
        error: None,
    };
    let _lock = match acquire_job_lock(&config.agent.state_dir, job_name) {
        Ok(f) => f,
        Err(e) => {
            report.error = Some(format!("{e:#}"));
            report.finished_at = now_rfc3339();
            let _ = write_report(&config.agent.state_dir, &report);
            return report;
        }
    };
    match run_disk_backup(client, &config.agent.id, job_name, devices) {
        Err(e) => {
            report.error = Some(e.to_string());
        }
        Ok(outcome) => {
            report.stats = Some(outcome.stats.clone());
            report.errors = outcome.errors.clone();
            match client.commit(&outcome.draft) {
                Err(e) => {
                    report.error = Some(format!("snapshot commit failed: {e:#}"));
                }
                Ok(manifest) => {
                    report.status = if outcome.errors.is_empty() {
                        RunStatus::Success
                    } else {
                        RunStatus::Partial
                    };
                    report.snapshot_id = Some(manifest.snapshot_id);
                }
            }
        }
    }
    report.finished_at = now_rfc3339();
    let _ = write_report(&config.agent.state_dir, &report);
    report
}

/// List snapshots visible to the agent's credential, optionally filtered by
/// job and sorted newest first.
pub fn list_history(
    client: &RemoteClient,
    job_filter: Option<&str>,
) -> anyhow::Result<Vec<SnapshotSummary>> {
    let mut snapshots = client.list_snapshots()?;
    if let Some(job) = job_filter {
        snapshots.retain(|s| s.job == job);
    }
    snapshots.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.snapshot_id.cmp(&a.snapshot_id))
    });
    Ok(snapshots)
}

/// Fetch a snapshot manifest and return entries matching `path_prefix`
/// (exact path or descendants). If no prefix is given, all entries match.
pub fn browse_entries<'a>(
    manifest: &'a Manifest,
    path_prefix: Option<&str>,
) -> anyhow::Result<Vec<&'a Entry>> {
    if let Some(p) = path_prefix {
        validate_snapshot_path(p).map_err(|e| anyhow::anyhow!(e))?;
    }
    let entries = manifest
        .entries
        .iter()
        .filter(|e| match path_prefix {
            None => true,
            Some(p) => {
                e.path() == p
                    || e.path()
                        .strip_prefix(p)
                        .is_some_and(|rest| rest.starts_with('/'))
            }
        })
        .collect();
    Ok(entries)
}

pub struct DiffSummary {
    pub older_snapshot: String,
    pub newer_snapshot: String,
    pub older_created_at: String,
    pub newer_created_at: String,
    pub path: String,
    /// True if the caller's snapshot arguments were reversed chronologically.
    pub swapped: bool,
    pub outcome: DiffOutcome,
}

/// Compare two snapshots' versions of `path`, always ordering older first.
pub fn diff_snapshots(
    client: &RemoteClient,
    first_snapshot: &str,
    second_snapshot: &str,
    path: &str,
) -> anyhow::Result<DiffSummary> {
    validate_snapshot_path(path).map_err(|e| anyhow::anyhow!(e))?;
    let first = client.get_manifest(first_snapshot)?;
    let second = client.get_manifest(second_snapshot)?;
    let swapped = first.created_at > second.created_at;
    let (older, newer) = if !swapped {
        (first, second)
    } else {
        (second, first)
    };
    let Some(older_entry) = older.find(path) else {
        bail!("path not found in snapshot {}: {path}", older.snapshot_id);
    };
    let Some(newer_entry) = newer.find(path) else {
        bail!("path not found in snapshot {}: {path}", newer.snapshot_id);
    };
    let older_reader = SnapshotBlockReader::new(client, older.snapshot_id.clone());
    let newer_reader = SnapshotBlockReader::new(client, newer.snapshot_id.clone());
    let older_label = format!(
        "server:{}:{} (older, {})",
        older.snapshot_id, path, older.created_at
    );
    let newer_label = format!(
        "server:{}:{} (newer, {})",
        newer.snapshot_id, path, newer.created_at
    );
    let outcome = diff_files(
        older_entry,
        newer_entry,
        &older_reader,
        &newer_reader,
        &older_label,
        &newer_label,
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    Ok(DiffSummary {
        older_snapshot: older.snapshot_id,
        newer_snapshot: newer.snapshot_id,
        older_created_at: older.created_at,
        newer_created_at: newer.created_at,
        path: path.to_string(),
        swapped,
        outcome,
    })
}

/// Restore a selected path from a snapshot using the shared restore engine.
pub fn restore_from_snapshot(
    client: &RemoteClient,
    snapshot_id: &str,
    path: &str,
    target: RestoreTarget,
    overwrite: bool,
    preserve_existing: bool,
) -> anyhow::Result<RestoreReport> {
    let manifest = client.get_manifest(snapshot_id)?;
    let selected = select_entries(&manifest, path).map_err(|e| anyhow::anyhow!(e))?;
    let reader = SnapshotBlockReader::new(client, manifest.snapshot_id.clone());
    let opts = RestoreOptions {
        target,
        overwrite,
        preserve_existing,
    };
    restore_entries(&reader, &selected, &opts).map_err(|e| anyhow::anyhow!(e))
}

// ---------------------------------------------------------------------------
// Windows Task Scheduler integration (schtasks.exe). On non-Windows systems
// these return a clear unsupported error; Linux scheduling uses cron.
// ---------------------------------------------------------------------------

/// Scheduled task path/name for an agent job.
pub fn task_name(agent_id: &str, job: &str) -> String {
    format!("IronVault\\{agent_id}\\{job}")
}

/// Build the `schtasks /Create` arguments for a daily backup task.
pub fn schtasks_create_args(
    task: &str,
    exe: &Path,
    config: &Path,
    job: &str,
    daily_at: &str,
) -> Vec<String> {
    let command = format!(
        "\"{}\" --config \"{}\" backup --job {}",
        exe.display(),
        config.display(),
        job
    );
    vec![
        "/Create".to_string(),
        "/F".to_string(),
        "/TN".to_string(),
        task.to_string(),
        "/SC".to_string(),
        "DAILY".to_string(),
        "/ST".to_string(),
        daily_at.to_string(),
        "/TR".to_string(),
        command,
    ]
}

/// Validate a 24-hour `HH:MM` time string.
pub fn validate_daily_time(value: &str) -> bool {
    let Some((h, m)) = value.split_once(':') else {
        return false;
    };
    if h.len() != 2 || m.len() != 2 {
        return false;
    }
    match (h.parse::<u32>(), m.parse::<u32>()) {
        (Ok(h), Ok(m)) => h < 24 && m < 60,
        _ => false,
    }
}

#[cfg(windows)]
fn run_schtasks(args: &[String]) -> anyhow::Result<String> {
    let output = Command::new("schtasks")
        .args(args)
        .output()
        .context("running schtasks.exe")?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    if !output.status.success() {
        bail!(
            "schtasks failed ({}): {}{}",
            output.status,
            stdout.trim(),
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(" | {}", stderr.trim())
            }
        );
    }
    Ok(stdout)
}

/// Install (or replace) a daily Windows scheduled task for `job`.
#[cfg(windows)]
pub fn install_windows_task(
    agent_id: &str,
    job: &str,
    exe: &Path,
    config: &Path,
    daily_at: &str,
) -> anyhow::Result<String> {
    if !validate_daily_time(daily_at) {
        bail!("daily time must be HH:MM in 24-hour format");
    }
    let task = task_name(agent_id, job);
    let args = schtasks_create_args(&task, exe, config, job, daily_at);
    run_schtasks(&args)
}

#[cfg(not(windows))]
pub fn install_windows_task(
    _agent_id: &str,
    _job: &str,
    _exe: &Path,
    _config: &Path,
    _daily_at: &str,
) -> anyhow::Result<String> {
    bail!("Windows Task Scheduler is only available on Windows; use cron on Linux")
}

/// Remove a scheduled Windows task for `job`.
#[cfg(windows)]
pub fn remove_windows_task(agent_id: &str, job: &str) -> anyhow::Result<String> {
    let task = task_name(agent_id, job);
    run_schtasks(&[
        "/Delete".to_string(),
        "/TN".to_string(),
        task,
        "/F".to_string(),
    ])
}

#[cfg(not(windows))]
pub fn remove_windows_task(_agent_id: &str, _job: &str) -> anyhow::Result<String> {
    bail!("Windows Task Scheduler is only available on Windows")
}

/// Query a scheduled Windows task.
#[cfg(windows)]
pub fn windows_task_status(agent_id: &str, job: &str) -> anyhow::Result<String> {
    let task = task_name(agent_id, job);
    run_schtasks(&[
        "/Query".to_string(),
        "/TN".to_string(),
        task,
        "/V".to_string(),
        "/FO".to_string(),
        "LIST".to_string(),
    ])
}

#[cfg(not(windows))]
pub fn windows_task_status(_agent_id: &str, _job: &str) -> anyhow::Result<String> {
    bail!("Windows Task Scheduler is only available on Windows")
}

/// Physical disk description returned by [`list_physical_disks`] (Windows).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalDiskInfo {
    pub number: u32,
    pub path: String,
    pub size_bytes: u64,
    pub model: Option<String>,
    pub bus_type: Option<String>,
    pub partition_style: Option<String>,
}

/// Enumerate Windows physical drives for raw whole-disk backup. Requires
/// Windows PowerShell (`Get-Disk`); disk access itself still requires an
/// elevated process.
#[cfg(windows)]
pub fn list_physical_disks() -> anyhow::Result<Vec<PhysicalDiskInfo>> {
    let script = "$ErrorActionPreference='Stop'; ConvertTo-Json -InputObject @(Get-Disk | Select-Object Number,FriendlyName,Size,BusType,PartitionStyle) -Compress";
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .output()
        .context("running powershell.exe to enumerate physical disks")?;
    if !output.status.success() {
        bail!(
            "physical disk enumeration failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let value: serde_json::Value = serde_json::from_str(&text).context("parsing Get-Disk JSON")?;
    let items = match value {
        serde_json::Value::Array(items) => items,
        other => vec![other],
    };
    let mut disks = Vec::new();
    for item in items {
        let Some(number) = item.get("Number").and_then(|v| v.as_u64()) else {
            continue;
        };
        let size_bytes = item
            .get("Size")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
            .unwrap_or(0);
        let model = item
            .get("FriendlyName")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let bus_type = item
            .get("BusType")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let partition_style = item
            .get("PartitionStyle")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        disks.push(PhysicalDiskInfo {
            number: number as u32,
            path: format!("\\\\.\\PhysicalDrive{number}"),
            size_bytes,
            model,
            bus_type,
            partition_style,
        });
    }
    disks.sort_by_key(|d| d.number);
    Ok(disks)
}

#[cfg(not(windows))]
pub fn list_physical_disks() -> anyhow::Result<Vec<PhysicalDiskInfo>> {
    bail!("physical disk enumeration is only available on Windows; use ironvault-recovery disks on Linux")
}

// ---------------------------------------------------------------------------
// Windows VSS (Volume Shadow Copy Service) support.
// ---------------------------------------------------------------------------

#[cfg_attr(not(windows), allow(dead_code))]
/// Map a logical Windows drive path to the same path beneath a VSS shadow
/// copy device object (e.g. `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy1`).
fn map_shadow_source(source: &Path, shadow_device: &str) -> anyhow::Result<PathBuf> {
    let text = source.to_string_lossy();
    let bytes = text.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        bail!(
            "VSS supports absolute Windows drive paths only (e.g. C:\\folder): {}",
            source.display()
        );
    }
    let rest = text[2..].replace('/', "\\");
    let mut mapped = shadow_device.trim_end_matches('\\').to_string();
    mapped.push_str(&rest);
    Ok(PathBuf::from(mapped))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn volume_root_for(source: &Path) -> anyhow::Result<String> {
    let text = source.to_string_lossy();
    let bytes = text.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        bail!(
            "VSS requires an absolute Windows drive path (e.g. C:\\folder): {}",
            source.display()
        );
    }
    Ok(format!("{}:\\", (bytes[0] as char).to_ascii_uppercase()))
}

#[cfg(windows)]
mod vss {
    use std::process::Command;

    use anyhow::{bail, Context};

    use super::{map_shadow_source, volume_root_for};

    pub struct ShadowSet {
        ids: Vec<String>,
    }

    impl ShadowSet {
        fn cleanup(&mut self) {
            for id in self.ids.drain(..) {
                let escaped = id.replace('\'', "''");
                let script = format!(
                    "$ErrorActionPreference='SilentlyContinue'; $s = Get-WmiObject -Class Win32_ShadowCopy | Where-Object {{ $_.ID -eq '{escaped}' }}; if ($s) {{ $s.Delete() | Out-Null }}"
                );
                let _ = Command::new("powershell.exe")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-ExecutionPolicy",
                        "Bypass",
                        "-Command",
                        &script,
                    ])
                    .output();
            }
        }
    }

    impl Drop for ShadowSet {
        fn drop(&mut self) {
            self.cleanup();
        }
    }

    fn create_shadow(volume_root: &str) -> anyhow::Result<(String, String)> {
        let escaped_root = volume_root.replace('\'', "''");
        let script = format!(
            "$ErrorActionPreference='Stop'; try {{ $r = ([wmiclass]'root\\cimv2:Win32_ShadowCopy').Create('{escaped_root}', 'ClientAccessible'); if ($r.ReturnValue -ne 0) {{ throw \"Win32_ShadowCopy.Create failed with code $($r.ReturnValue)\" }}; $s = Get-WmiObject -Class Win32_ShadowCopy | Where-Object {{ $_.ID -eq $r.ShadowID }}; if (-not $s) {{ throw 'created shadow copy was not found' }}; Write-Output ('SHADOW_ID=' + $s.ID); Write-Output ('SHADOW_DEVICE=' + $s.DeviceObject) }} catch {{ Write-Error $_.Exception.Message; exit 1 }}"
        );
        let output = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &script,
            ])
            .output()
            .context("running powershell.exe to create a VSS shadow copy")?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        if !output.status.success() {
            bail!(
                "VSS shadow copy creation failed for {volume_root} (run elevated / check the Volume Shadow Copy service): {} {}",
                stderr.trim(),
                stdout.trim()
            );
        }
        let mut id = None;
        let mut device = None;
        for line in stdout.lines() {
            let line = line.trim();
            if let Some(value) = line.strip_prefix("SHADOW_ID=") {
                id = Some(value.trim().to_string());
            } else if let Some(value) = line.strip_prefix("SHADOW_DEVICE=") {
                device = Some(value.trim().to_string());
            }
        }
        let id = id
            .filter(|s| !s.is_empty())
            .context("VSS output missing SHADOW_ID")?;
        let device = device
            .filter(|s| !s.is_empty())
            .context("VSS output missing SHADOW_DEVICE")?;
        Ok((id, device))
    }

    pub fn create_shadow_sources(
        sources: &[std::path::PathBuf],
    ) -> anyhow::Result<(Vec<(std::path::PathBuf, std::path::PathBuf)>, ShadowSet)> {
        let mut roots: Vec<String> = Vec::new();
        for source in sources {
            let root = volume_root_for(source)?;
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        let mut set = ShadowSet { ids: Vec::new() };
        let mut devices: Vec<(String, String)> = Vec::new();
        for root in &roots {
            let (id, device) = create_shadow(root)?;
            set.ids.push(id);
            devices.push((root.clone(), device));
        }
        let mut mappings = Vec::new();
        for source in sources {
            let root = volume_root_for(source)?;
            let device = devices
                .iter()
                .find(|(r, _)| r == &root)
                .map(|(_, d)| d.as_str())
                .context("internal VSS mapping error")?;
            mappings.push((source.clone(), map_shadow_source(source, device)?));
        }
        Ok((mappings, set))
    }
}

// ---------------------------------------------------------------------------
// Linux scheduling helpers (cron and per-user systemd timers). On Windows
// these are unsupported; Windows uses Task Scheduler integration above.
// ---------------------------------------------------------------------------

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Validate a five-field cron expression (basic shape check).
pub fn validate_cron_schedule(schedule: &str) -> bool {
    let fields: Vec<&str> = schedule.split_whitespace().collect();
    fields.len() == 5
        && fields.iter().all(|field| {
            !field.is_empty()
                && field.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '*' | '/' | ',' | '-' | '?' | '#')
                })
        })
}

/// Build a crontab line running a backup job with a trailing marker comment.
pub fn cron_line(exe: &Path, config: &Path, agent_id: &str, job: &str, schedule: &str) -> String {
    format!(
        "{} {} --config {} backup --job {} # ironvault:{}:{}",
        schedule,
        shell_quote(&exe.display().to_string()),
        shell_quote(&config.display().to_string()),
        job,
        agent_id,
        job
    )
}

#[cfg_attr(not(unix), allow(dead_code))]
fn cron_marker(agent_id: &str, job: &str) -> String {
    format!("# ironvault:{agent_id}:{job}")
}

#[cfg(unix)]
fn read_crontab() -> String {
    Command::new("crontab")
        .arg("-l")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}

#[cfg(unix)]
fn write_crontab(content: &str) -> anyhow::Result<()> {
    let tmp = std::env::temp_dir().join(format!("ironvault-crontab-{}", random_hex(4)));
    stdfs::write(&tmp, content)?;
    let output = Command::new("crontab")
        .arg(&tmp)
        .output()
        .context("running crontab")?;
    let _ = stdfs::remove_file(&tmp);
    if !output.status.success() {
        bail!(
            "crontab failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Install or replace a per-user cron entry for a job.
#[cfg(unix)]
pub fn install_cron_entry(
    exe: &Path,
    config: &Path,
    agent_id: &str,
    job: &str,
    schedule: &str,
) -> anyhow::Result<String> {
    if !validate_cron_schedule(schedule) {
        bail!("schedule must be a five-field cron expression, e.g. '0 2 * * *'");
    }
    let canonical_exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let canonical_config = std::fs::canonicalize(config).unwrap_or_else(|_| config.to_path_buf());
    let marker = cron_marker(agent_id, job);
    let line = cron_line(&canonical_exe, &canonical_config, agent_id, job, schedule);
    let existing = read_crontab();
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|l| !l.contains(&marker))
        .map(|l| l.to_string())
        .collect();
    lines.push(line.clone());
    let mut content = lines.join("\n");
    if !content.ends_with('\n') {
        content.push('\n');
    }
    write_crontab(&content)?;
    Ok(line)
}

#[cfg(not(unix))]
pub fn install_cron_entry(
    _exe: &Path,
    _config: &Path,
    _agent_id: &str,
    _job: &str,
    _schedule: &str,
) -> anyhow::Result<String> {
    bail!("cron integration is only available on Linux/Unix; use Task Scheduler on Windows")
}

/// Remove the cron entry for a job.
#[cfg(unix)]
pub fn remove_cron_entry(agent_id: &str, job: &str) -> anyhow::Result<bool> {
    let marker = cron_marker(agent_id, job);
    let existing = read_crontab();
    let had = existing.lines().any(|l| l.contains(&marker));
    if !had {
        return Ok(false);
    }
    let lines: Vec<&str> = existing.lines().filter(|l| !l.contains(&marker)).collect();
    let mut content = lines.join("\n");
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    write_crontab(&content)?;
    Ok(true)
}

#[cfg(not(unix))]
pub fn remove_cron_entry(_agent_id: &str, _job: &str) -> anyhow::Result<bool> {
    bail!("cron integration is only available on Linux/Unix")
}

pub fn systemd_unit_base(agent_id: &str, job: &str) -> String {
    format!("ironvault-{}-{}", agent_id, job)
}

/// Build a systemd user service unit for a backup job.
pub fn systemd_service_unit(description: &str, exe: &Path, config: &Path, job: &str) -> String {
    format!(
        "[Unit]\nDescription={description}\n\n[Service]\nType=oneshot\nExecStart=\"{}\" --config \"{}\" backup --job {}\n",
        exe.display(),
        config.display(),
        job
    )
}

/// Build a systemd user timer unit that runs daily at HH:MM.
pub fn systemd_timer_unit(description: &str, service_unit: &str, daily_at: &str) -> String {
    format!(
        "[Unit]\nDescription={description} schedule\n\n[Timer]\nOnCalendar=*-*-* {}:00\nPersistent=true\nUnit={service_unit}.service\n\n[Install]\nWantedBy=timers.target\n",
        daily_at
    )
}

/// Install per-user systemd service + timer unit files and enable them when
/// `systemctl --user` is available. Returns the unit base name.
pub fn install_systemd_timer(
    exe: &Path,
    config: &Path,
    agent_id: &str,
    job: &str,
    daily_at: &str,
) -> anyhow::Result<String> {
    if !validate_daily_time(daily_at) {
        bail!("daily time must be HH:MM in 24-hour format");
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is not set; cannot locate user systemd directory"))?;
    let unit_dir = home.join(".config").join("systemd").join("user");
    stdfs::create_dir_all(&unit_dir)?;
    let base = systemd_unit_base(agent_id, job);
    let desc = format!("IronVault backup job {job} ({agent_id})");
    let service = systemd_service_unit(&desc, exe, config, job);
    let timer = systemd_timer_unit(&desc, &base, daily_at);
    stdfs::write(unit_dir.join(format!("{base}.service")), service)?;
    stdfs::write(unit_dir.join(format!("{base}.timer")), timer)?;
    match Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status()
    {
        Ok(s) if s.success() => {
            let _ = Command::new("systemctl")
                .args(["--user", "enable", "--now", &format!("{base}.timer")])
                .status();
        }
        _ => {}
    }
    Ok(format!(
        "{} (files written to {})",
        base,
        unit_dir.display()
    ))
}

#[cfg(test)]
mod schedule_tests {
    use super::*;

    #[test]
    fn cron_schedule_validation() {
        assert!(validate_cron_schedule("0 2 * * *"));
        assert!(validate_cron_schedule("*/15 3 * * 1-5"));
        assert!(!validate_cron_schedule("0 2 * *"));
        assert!(!validate_cron_schedule("bad;rm -rf /"));
    }

    #[test]
    fn cron_line_quotes_paths() {
        let line = cron_line(
            Path::new("/usr/local/bin/ironvault-agent"),
            Path::new("/home/a b/agent.toml"),
            "laptop",
            "docs",
            "0 2 * * *",
        );
        assert!(line.starts_with("0 2 * * * '/usr/local/bin/ironvault-agent'"));
        assert!(line.contains("'/home/a b/agent.toml'"));
        assert!(line.ends_with("# ironvault:laptop:docs"));
    }

    #[test]
    fn systemd_units_include_expected_fields() {
        let service = systemd_service_unit(
            "IronVault backup",
            Path::new("/usr/local/bin/ironvault-agent"),
            Path::new("/etc/ironvault/agent.toml"),
            "docs",
        );
        assert!(service.contains("Type=oneshot"));
        assert!(service.contains("backup --job docs"));
        let timer = systemd_timer_unit("IronVault backup", "ironvault-laptop-docs", "02:30");
        assert!(timer.contains("OnCalendar=*-*-* 02:30:00"));
        assert!(timer.contains("Unit=ironvault-laptop-docs.service"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_time_validation() {
        assert!(validate_daily_time("00:00"));
        assert!(validate_daily_time("23:59"));
        assert!(!validate_daily_time("24:00"));
        assert!(!validate_daily_time("2:00"));
        assert!(!validate_daily_time("12:60"));
        assert!(!validate_daily_time("abc"));
    }

    #[test]
    fn schtasks_args_quote_paths_and_job() {
        let args = schtasks_create_args(
            "IronVault\\laptop\\docs",
            Path::new("C:\\Program Files\\IronVault\\ironvault-agent.exe"),
            Path::new("C:\\Users\\alice\\agent.toml"),
            "docs",
            "02:30",
        );
        assert!(args.contains(&"/Create".to_string()));
        let tr = args
            .iter()
            .find(|a| a.contains("ironvault-agent.exe"))
            .unwrap();
        assert!(tr.starts_with("\"C:\\Program Files\\IronVault\\ironvault-agent.exe\""));
        assert!(tr.contains("--config \"C:\\Users\\alice\\agent.toml\""));
        assert!(tr.contains("backup --job docs"));
    }

    #[test]
    fn vss_shadow_path_mapping_preserves_relative_path() {
        let device = r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy3";
        let mapped = map_shadow_source(Path::new(r"C:\Users\alice\docs\a.txt"), device).unwrap();
        assert_eq!(
            mapped.to_string_lossy(),
            r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy3\Users\alice\docs\a.txt"
        );
        assert!(map_shadow_source(Path::new("relative/path"), device).is_err());
        assert!(map_shadow_source(Path::new("/unix/path"), device).is_err());
        assert_eq!(volume_root_for(Path::new(r"d:\data\file")).unwrap(), r"D:\");
    }
}

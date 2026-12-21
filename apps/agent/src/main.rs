use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use ironvault_agent_ops::{
    browse_entries, diff_snapshots, install_cron_entry, install_systemd_timer,
    install_windows_task, latest_reports, list_history, list_physical_disks, remove_cron_entry,
    remove_windows_task, restore_from_snapshot, run_disk_job, run_job, windows_task_status,
    RunStatus,
};
use ironvault_client::RemoteClient;
use ironvault_core::config::{load_agent_config, AgentConfig};
use ironvault_core::diff::DiffOutcome;
use ironvault_core::manifest::Entry;
use ironvault_core::restore::RestoreTarget;

const EXIT_OK: u8 = 0;
const EXIT_FAILURE: u8 = 1;
const EXIT_PARTIAL: u8 = 2;
const EXIT_CONFIG: u8 = 3;

#[derive(Parser, Debug)]
#[command(
    name = "ironvault-agent",
    version,
    about = "IronVault Linux/Windows CLI backup agent"
)]
struct Cli {
    /// Path to the agent TOML configuration file.
    #[arg(short, long)]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Debug)]
struct JobArg {
    /// Limit the operation to one configured job.
    #[arg(long)]
    job: Option<String>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Validate the agent configuration file.
    ValidateConfig,
    /// Run a backup job (or all jobs) and commit snapshots to the server.
    Backup(JobArg),
    /// Back up raw disk/partition device(s) as a whole-disk image snapshot.
    BackupDisk {
        /// Job name recorded in the snapshot.
        #[arg(long)]
        job: String,
        /// Block device or disk image path to capture (repeatable). On Windows
        /// use raw paths such as \\.\PhysicalDrive0 (requires elevation).
        #[arg(long = "device", required = true)]
        devices: Vec<PathBuf>,
    },
    /// List physical disks usable for raw whole-disk backup (Windows only).
    ListDisks {
        #[arg(long)]
        json: bool,
    },
    /// Show the last recorded run status per job.
    Status,
    /// List committed snapshots available to this agent.
    History {
        #[arg(long)]
        job: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Browse entries in a snapshot, optionally filtered by path prefix.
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
    /// Restore a file or directory from a snapshot.
    Restore {
        snapshot_id: String,
        path: String,
        /// Restore under this directory instead of the original location.
        #[arg(long)]
        to: Option<PathBuf>,
        /// Allow replacing existing files/symlinks at the destination.
        #[arg(long)]
        overwrite: bool,
        /// Do not preserve the existing version before replacing it.
        #[arg(long)]
        no_preserve: bool,
    },
    /// Install a daily Windows Task Scheduler task for a job (Windows only).
    InstallTask {
        /// Job to schedule.
        #[arg(long)]
        job: String,
        /// Local daily start time in 24-hour HH:MM format.
        #[arg(long, default_value = "02:00")]
        daily_at: String,
        /// Agent executable to launch (defaults to this executable).
        #[arg(long)]
        exe: Option<PathBuf>,
    },
    /// Remove a scheduled Windows task for a job (Windows only).
    RemoveTask {
        #[arg(long)]
        job: String,
    },
    /// Query a scheduled Windows task for a job (Windows only).
    TaskStatus {
        #[arg(long)]
        job: String,
    },
    /// Install a user cron entry for a job (Linux/Unix only).
    InstallCron {
        #[arg(long)]
        job: String,
        /// Five-field cron schedule expression.
        #[arg(long, default_value = "0 2 * * *")]
        schedule: String,
        #[arg(long)]
        exe: Option<PathBuf>,
    },
    /// Remove a user cron entry for a job (Linux/Unix only).
    RemoveCron {
        #[arg(long)]
        job: String,
    },
    /// Install a per-user systemd service + timer for a job (Linux).
    InstallSystemdTimer {
        #[arg(long)]
        job: String,
        #[arg(long, default_value = "02:00")]
        daily_at: String,
        #[arg(long)]
        exe: Option<PathBuf>,
    },
}

fn load_config(path: &Path) -> Result<AgentConfig, ExitCode> {
    match load_agent_config(path) {
        Ok(c) => Ok(c),
        Err(e) => {
            eprintln!("configuration error: {e}");
            Err(ExitCode::from(EXIT_CONFIG))
        }
    }
}

fn client_for(config: &AgentConfig) -> Result<RemoteClient, ExitCode> {
    match RemoteClient::from_settings(&config.agent) {
        Ok(c) => Ok(c),
        Err(e) => {
            eprintln!("failed to initialize client: {e:#}");
            Err(ExitCode::from(EXIT_FAILURE))
        }
    }
}

fn cmd_backup(config: &AgentConfig, args: JobArg) -> ExitCode {
    let client = match client_for(config) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let jobs = match &args.job {
        Some(name) => match config.job(name) {
            Some(j) => vec![j],
            None => {
                eprintln!("unknown job: {name}");
                return ExitCode::from(EXIT_CONFIG);
            }
        },
        None => config.jobs.iter().collect(),
    };
    let mut worst = EXIT_OK;
    for job in jobs {
        let report = run_job(config, &client, job);
        match report.status {
            RunStatus::Success | RunStatus::Partial => {
                let stats = report.stats.as_ref();
                println!(
                    "job '{}': snapshot {} committed ({} files, {} dirs, {} symlinks, {} bytes, {} new blocks, {} reused blocks, {} errors)",
                    job.name,
                    report.snapshot_id.as_deref().unwrap_or("-"),
                    stats.map(|s| s.files).unwrap_or(0),
                    stats.map(|s| s.directories).unwrap_or(0),
                    stats.map(|s| s.symlinks).unwrap_or(0),
                    stats.map(|s| s.bytes).unwrap_or(0),
                    stats.map(|s| s.blocks_new).unwrap_or(0),
                    stats.map(|s| s.blocks_reused).unwrap_or(0),
                    report.errors.len()
                );
                for err in &report.errors {
                    eprintln!("  error: {}: {}", err.path, err.message);
                }
                if let Some(err) = &report.error {
                    eprintln!("  note: {err}");
                }
            }
            RunStatus::Failure => {
                eprintln!(
                    "job '{}' failed: {}",
                    job.name,
                    report.error.as_deref().unwrap_or("unknown error")
                );
            }
        }
        worst = match (worst, report.status) {
            (_, RunStatus::Failure) => EXIT_FAILURE,
            (EXIT_FAILURE, _) => EXIT_FAILURE,
            (_, RunStatus::Partial) => EXIT_PARTIAL,
            _ => worst,
        };
    }
    ExitCode::from(worst)
}

fn cmd_list_disks(json: bool) -> ExitCode {
    match list_physical_disks() {
        Ok(disks) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&disks).unwrap_or_default()
                );
            } else if disks.is_empty() {
                println!("no physical disks found");
            } else {
                for disk in disks {
                    println!(
                        "{}  {}  model={}  bus={}  partition_style={}",
                        disk.path,
                        disk.size_bytes,
                        disk.model.as_deref().unwrap_or("-"),
                        disk.bus_type.as_deref().unwrap_or("-"),
                        disk.partition_style.as_deref().unwrap_or("-")
                    );
                }
            }
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("disk listing failed: {e:#}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn cmd_backup_disk(config: &AgentConfig, job: String, devices: Vec<PathBuf>) -> ExitCode {
    let client = match client_for(config) {
        Ok(c) => c,
        Err(code) => return code,
    };
    if let Err(e) = ironvault_core::manifest::validate_job_name(&job) {
        eprintln!("invalid job name: {e}");
        return ExitCode::from(EXIT_CONFIG);
    }
    let report = run_disk_job(config, &client, &job, &devices);
    match report.status {
        RunStatus::Success | RunStatus::Partial => {
            let stats = report.stats.as_ref();
            println!(
                "disk job '{}': snapshot {} committed ({} disk image(s), {} bytes, {} new blocks, {} reused blocks, {} errors)",
                job,
                report.snapshot_id.as_deref().unwrap_or("-"),
                stats.map(|s| s.disk_images).unwrap_or(0),
                stats.map(|s| s.bytes).unwrap_or(0),
                stats.map(|s| s.blocks_new).unwrap_or(0),
                stats.map(|s| s.blocks_reused).unwrap_or(0),
                report.errors.len()
            );
            for err in &report.errors {
                eprintln!("  error: {}: {}", err.path, err.message);
            }
            if report.status == RunStatus::Partial {
                ExitCode::from(EXIT_PARTIAL)
            } else {
                ExitCode::from(EXIT_OK)
            }
        }
        RunStatus::Failure => {
            eprintln!(
                "disk job '{}' failed: {}",
                job,
                report.error.as_deref().unwrap_or("unknown error")
            );
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn cmd_status(config: &AgentConfig) -> ExitCode {
    let latest = latest_reports(&config.agent.state_dir);
    if latest.is_empty() {
        println!("no runs recorded in {}", config.agent.state_dir.display());
        return ExitCode::from(EXIT_OK);
    }
    println!(
        "{:<16} {:<8} {:<28} {:<34} {:>7} {:>7}",
        "JOB", "STATUS", "FINISHED_AT", "SNAPSHOT", "FILES", "ERRORS"
    );
    for (job, report) in latest {
        let stats = report.stats.as_ref();
        println!(
            "{:<16} {:<8} {:<28} {:<34} {:>7} {:>7}",
            job,
            report.status.as_str(),
            report.finished_at,
            report.snapshot_id.as_deref().unwrap_or("-"),
            stats.map(|s| s.files).unwrap_or(0),
            report.errors.len() + usize::from(report.error.is_some())
        );
        if let Some(err) = &report.error {
            println!("  last error: {err}");
        }
    }
    ExitCode::from(EXIT_OK)
}

fn cmd_history(config: &AgentConfig, job_filter: Option<String>, json: bool) -> ExitCode {
    let client = match client_for(config) {
        Ok(c) => c,
        Err(code) => return code,
    };
    match list_history(&client, job_filter.as_deref()) {
        Ok(snapshots) => {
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

fn format_entry(entry: &Entry) -> String {
    match entry {
        Entry::File {
            path, size, blocks, ..
        } => format!("file     {:>12}  {} ({} blocks)", size, path, blocks.len()),
        Entry::Dir { path, .. } => format!("dir                   {path}/"),
        Entry::Symlink { path, target, .. } => format!("symlink               {path} -> {target}"),
        Entry::DiskImage {
            path, size, device, ..
        } => format!("disk     {size:>12}  {path} (source {device})"),
    }
}

fn cmd_browse(
    config: &AgentConfig,
    snapshot_id: String,
    path: Option<String>,
    json: bool,
) -> ExitCode {
    let client = match client_for(config) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let manifest = match client.get_manifest(&snapshot_id) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("browse failed: {e:#}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let entries = match browse_entries(&manifest, path.as_deref()) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("browse failed: {e:#}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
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
        println!("{}", format_entry(entry));
    }
    ExitCode::from(EXIT_OK)
}

fn cmd_diff(
    config: &AgentConfig,
    first_snapshot: String,
    second_snapshot: String,
    path: String,
) -> ExitCode {
    let client = match client_for(config) {
        Ok(c) => c,
        Err(code) => return code,
    };
    match diff_snapshots(&client, &first_snapshot, &second_snapshot, &path) {
        Ok(summary) => {
            if summary.swapped {
                eprintln!(
                    "note: arguments were not in chronological order; showing {} (older) vs {} (newer)",
                    summary.older_snapshot, summary.newer_snapshot
                );
            }
            match summary.outcome {
                DiffOutcome::Text {
                    unified_diff,
                    identical,
                } => {
                    if identical {
                        println!("files are identical");
                    } else {
                        print!("{unified_diff}");
                    }
                }
                DiffOutcome::Structured {
                    summary, identical, ..
                } => {
                    if identical {
                        println!("documents are identical");
                    } else {
                        print!("{summary}");
                    }
                }
                DiffOutcome::Unsupported { reason } => {
                    println!("unsupported comparison: {reason}");
                }
            }
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("diff failed: {e:#}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn cmd_restore(
    config: &AgentConfig,
    snapshot_id: String,
    path: String,
    to: Option<PathBuf>,
    overwrite: bool,
    no_preserve: bool,
) -> ExitCode {
    let client = match client_for(config) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let target = match &to {
        Some(dir) => RestoreTarget::Directory(dir.clone()),
        None => RestoreTarget::Original,
    };
    // Preserve the display target before moving `target` into the call.
    let target_label = match &to {
        Some(dir) => dir.display().to_string(),
        None => "original location(s)".to_string(),
    };
    match restore_from_snapshot(
        &client,
        &snapshot_id,
        &path,
        target,
        overwrite,
        !no_preserve,
    ) {
        Ok(report) => {
            println!(
                "restored {} file(s), {} directorie(s), {} symlink(s), {} bytes into {}",
                report.restored_files.len(),
                report.restored_directories.len(),
                report.restored_symlinks.len(),
                report.bytes_written,
                target_label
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
            eprintln!("restore failed: {e:#}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn require_job(config: &AgentConfig, name: &str) -> Result<(), ExitCode> {
    if config.job(name).is_none() {
        eprintln!("unknown job: {name}");
        Err(ExitCode::from(EXIT_CONFIG))
    } else {
        Ok(())
    }
}

fn cmd_install_task(
    config: &AgentConfig,
    config_path: &Path,
    job: &str,
    daily_at: &str,
    exe: Option<PathBuf>,
) -> ExitCode {
    if let Err(code) = require_job(config, job) {
        return code;
    }
    let exe = match exe {
        Some(path) => path,
        None => match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cannot determine agent executable path: {e}");
                return ExitCode::from(EXIT_FAILURE);
            }
        },
    };
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let config_abs =
        std::fs::canonicalize(config_path).unwrap_or_else(|_| config_path.to_path_buf());
    match install_windows_task(&config.agent.id, job, &exe, &config_abs, daily_at) {
        Ok(out) => {
            println!(
                "installed Windows task '{}' for job '{}' at {} daily",
                ironvault_agent_ops::task_name(&config.agent.id, job),
                job,
                daily_at
            );
            if !out.trim().is_empty() {
                println!("{}", out.trim());
            }
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("install-task failed: {e:#}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn cmd_remove_task(config: &AgentConfig, job: &str) -> ExitCode {
    if let Err(code) = require_job(config, job) {
        return code;
    }
    match remove_windows_task(&config.agent.id, job) {
        Ok(out) => {
            println!("removed Windows task for job '{job}'");
            if !out.trim().is_empty() {
                println!("{}", out.trim());
            }
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("remove-task failed: {e:#}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn cmd_task_status(config: &AgentConfig, job: &str) -> ExitCode {
    if let Err(code) = require_job(config, job) {
        return code;
    }
    match windows_task_status(&config.agent.id, job) {
        Ok(out) => {
            print!("{out}");
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("task-status failed: {e:#}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn resolve_exe(exe: Option<PathBuf>) -> Result<PathBuf, ExitCode> {
    let exe = match exe {
        Some(path) => path,
        None => match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cannot determine agent executable path: {e}");
                return Err(ExitCode::from(EXIT_FAILURE));
            }
        },
    };
    Ok(std::fs::canonicalize(&exe).unwrap_or(exe))
}

fn cmd_install_cron(
    config: &AgentConfig,
    config_path: &Path,
    job: &str,
    schedule: &str,
    exe: Option<PathBuf>,
) -> ExitCode {
    if let Err(code) = require_job(config, job) {
        return code;
    }
    let exe = match resolve_exe(exe) {
        Ok(p) => p,
        Err(code) => return code,
    };
    match install_cron_entry(&exe, config_path, &config.agent.id, job, schedule) {
        Ok(line) => {
            println!("installed cron entry:");
            println!("{line}");
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("install-cron failed: {e:#}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn cmd_remove_cron(config: &AgentConfig, job: &str) -> ExitCode {
    if let Err(code) = require_job(config, job) {
        return code;
    }
    match remove_cron_entry(&config.agent.id, job) {
        Ok(true) => {
            println!("removed cron entry for job '{job}'");
            ExitCode::from(EXIT_OK)
        }
        Ok(false) => {
            println!("no cron entry found for job '{job}'");
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("remove-cron failed: {e:#}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn cmd_install_systemd_timer(
    config: &AgentConfig,
    config_path: &Path,
    job: &str,
    daily_at: &str,
    exe: Option<PathBuf>,
) -> ExitCode {
    if let Err(code) = require_job(config, job) {
        return code;
    }
    let exe = match resolve_exe(exe) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let config_abs =
        std::fs::canonicalize(config_path).unwrap_or_else(|_| config_path.to_path_buf());
    match install_systemd_timer(&exe, &config_abs, &config.agent.id, job, daily_at) {
        Ok(unit) => {
            println!("installed systemd user timer {unit} daily at {daily_at}");
            ExitCode::from(EXIT_OK)
        }
        Err(e) => {
            eprintln!("install-systemd-timer failed: {e:#}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let config = match load_config(&cli.config) {
        Ok(c) => c,
        Err(code) => return code,
    };
    match cli.command {
        Command::ValidateConfig => {
            println!(
                "configuration is valid ({} job(s), agent '{}')",
                config.jobs.len(),
                config.agent.id
            );
            ExitCode::from(EXIT_OK)
        }
        Command::Backup(args) => cmd_backup(&config, args),
        Command::BackupDisk { job, devices } => cmd_backup_disk(&config, job, devices),
        Command::ListDisks { json } => cmd_list_disks(json),
        Command::Status => cmd_status(&config),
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
            overwrite,
            no_preserve,
        } => cmd_restore(&config, snapshot_id, path, to, overwrite, no_preserve),
        Command::InstallTask { job, daily_at, exe } => {
            cmd_install_task(&config, &cli.config, &job, &daily_at, exe)
        }
        Command::RemoveTask { job } => cmd_remove_task(&config, &job),
        Command::TaskStatus { job } => cmd_task_status(&config, &job),
        Command::InstallCron { job, schedule, exe } => {
            cmd_install_cron(&config, &cli.config, &job, &schedule, exe)
        }
        Command::RemoveCron { job } => cmd_remove_cron(&config, &job),
        Command::InstallSystemdTimer { job, daily_at, exe } => {
            cmd_install_systemd_timer(&config, &cli.config, &job, &daily_at, exe)
        }
    }
}

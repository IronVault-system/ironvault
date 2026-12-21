//! Optional native filesystem snapshot providers (ZFS, Btrfs, LVM) used to
//! read a consistent point-in-time view while recording the original source
//! paths in manifests.
//!
//! Providers shell out to standard system tools (`zfs`, `btrfs`, `lvs`,
//! `lvcreate`, `lvremove`, `mount`, `umount`). Failures abort the backup before
//! scanning unless cleanup after a successful scan also fails (reported as a
//! partial run). Temporary snapshots are destroyed on cleanup and best-effort
//! in `Drop`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{bail, Context};
use ironvault_core::config::JobConfig;

#[derive(Clone)]
pub(crate) struct SnapshotTools {
    pub zfs: PathBuf,
    pub btrfs: PathBuf,
    pub lvs: PathBuf,
    pub lvcreate: PathBuf,
    pub lvremove: PathBuf,
    pub mount: PathBuf,
    pub umount: PathBuf,
    pub mountinfo: PathBuf,
}

impl Default for SnapshotTools {
    fn default() -> Self {
        Self {
            zfs: PathBuf::from("zfs"),
            btrfs: PathBuf::from("btrfs"),
            lvs: PathBuf::from("lvs"),
            lvcreate: PathBuf::from("lvcreate"),
            lvremove: PathBuf::from("lvremove"),
            mount: PathBuf::from("mount"),
            umount: PathBuf::from("umount"),
            mountinfo: PathBuf::from("/proc/self/mountinfo"),
        }
    }
}

struct ZfsSnapshot {
    dataset: String,
    snapshot: String,
}

struct LvmSnapshot {
    original_mount: PathBuf,
    original_root: PathBuf,
    source_device: String,
    vg: String,
    snapshot_lv: String,
    mount_dir: PathBuf,
}

enum SnapshotResources {
    None,
    Zfs(Vec<ZfsSnapshot>),
    Btrfs(Vec<PathBuf>),
    Lvm(Vec<LvmSnapshot>),
}

pub(crate) struct SnapshotGuard {
    mappings: Vec<(PathBuf, PathBuf)>,
    resources: SnapshotResources,
    tools: SnapshotTools,
}

impl SnapshotGuard {
    pub(crate) fn mappings(&self) -> &[(PathBuf, PathBuf)] {
        &self.mappings
    }

    pub(crate) fn cleanup(mut self) -> anyhow::Result<()> {
        self.cleanup_inner()
    }

    fn cleanup_inner(&mut self) -> anyhow::Result<()> {
        let resources = std::mem::replace(&mut self.resources, SnapshotResources::None);
        match resources {
            SnapshotResources::None => Ok(()),
            SnapshotResources::Zfs(snapshots) => {
                let mut errors = Vec::new();
                for snapshot in snapshots {
                    let target = format!("{}@{}", snapshot.dataset, snapshot.snapshot);
                    if let Err(e) = run_checked(
                        &self.tools.zfs,
                        &[OsString::from("destroy"), OsString::from(target)],
                        "destroying ZFS snapshot",
                    ) {
                        errors.push(format!("{e:#}"));
                    }
                }
                if errors.is_empty() {
                    Ok(())
                } else {
                    bail!("ZFS snapshot cleanup failed: {}", errors.join("; "))
                }
            }
            SnapshotResources::Btrfs(targets) => {
                let mut errors = Vec::new();
                for target in targets {
                    if let Err(e) = run_checked(
                        &self.tools.btrfs,
                        &[
                            OsString::from("subvolume"),
                            OsString::from("delete"),
                            target.as_os_str().to_os_string(),
                        ],
                        "deleting Btrfs snapshot",
                    ) {
                        errors.push(format!("{e:#}"));
                    }
                }
                if errors.is_empty() {
                    Ok(())
                } else {
                    bail!("Btrfs snapshot cleanup failed: {}", errors.join("; "))
                }
            }
            SnapshotResources::Lvm(snapshots) => {
                let mut errors = Vec::new();
                for snapshot in snapshots.into_iter().rev() {
                    if let Err(e) = run_checked(
                        &self.tools.umount,
                        &[snapshot.mount_dir.as_os_str().to_os_string()],
                        "unmounting LVM snapshot",
                    ) {
                        errors.push(format!("{e:#}"));
                    } else {
                        let _ = fs::remove_dir(&snapshot.mount_dir);
                    }
                    let lv = format!("{}/{}", snapshot.vg, snapshot.snapshot_lv);
                    if let Err(e) = run_checked(
                        &self.tools.lvremove,
                        &[OsString::from("-f"), OsString::from(lv)],
                        "removing LVM snapshot",
                    ) {
                        errors.push(format!("{e:#}"));
                    }
                }
                if errors.is_empty() {
                    Ok(())
                } else {
                    bail!("LVM snapshot cleanup failed: {}", errors.join("; "))
                }
            }
        }
    }
}

impl Drop for SnapshotGuard {
    fn drop(&mut self) {
        let _ = self.cleanup_inner();
    }
}

fn status_text(output: &Output) -> String {
    output
        .status
        .code()
        .map(|code| format!("exit code {code}"))
        .unwrap_or_else(|| "terminated by signal".to_string())
}

fn output_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

fn run_checked<S: AsRef<OsStr>>(
    program: &Path,
    args: &[S],
    action: &str,
) -> anyhow::Result<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("{action}: failed to run {}", program.display()))?;
    if !output.status.success() {
        let stderr = output_text(&output.stderr);
        let stdout = output_text(&output.stdout);
        let mut message = format!(
            "{action} (`{}`) failed ({})",
            program.display(),
            status_text(&output)
        );
        if !stderr.is_empty() {
            message.push_str(&format!(": {stderr}"));
        }
        if !stdout.is_empty() {
            message.push_str(&format!(" [stdout: {stdout}]"));
        }
        bail!(message);
    }
    Ok(output_text(&output.stdout))
}

fn sanitize_name(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn sanitize_name_limit(raw: &str, max_len: usize) -> String {
    let mut value = sanitize_name(raw);
    if value.len() > max_len {
        value.truncate(max_len);
    }
    value
}

fn sanitize_lvm_name(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn parse_mountinfo_line(line: &str) -> Option<MountEntry> {
    let fields: Vec<&str> = line.split(' ').collect();
    let separator = fields.iter().position(|field| *field == "-")?;
    if separator < 6 || fields.len() <= separator + 3 {
        return None;
    }
    Some(MountEntry {
        root: PathBuf::from(unescape_mountinfo(fields[3])),
        mountpoint: PathBuf::from(unescape_mountinfo(fields[4])),
        fstype: fields[separator + 1].to_string(),
        source: unescape_mountinfo(fields[separator + 2]),
    })
}

struct MountEntry {
    root: PathBuf,
    mountpoint: PathBuf,
    #[allow(dead_code)]
    fstype: String,
    source: String,
}

fn unescape_mountinfo(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let decoded =
                (bytes[i + 1] - b'0') * 64 + (bytes[i + 2] - b'0') * 8 + (bytes[i + 3] - b'0');
            out.push(decoded);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    text.lines().filter_map(parse_mountinfo_line).collect()
}

fn mount_for_source<'a>(entries: &'a [MountEntry], source: &Path) -> Option<&'a MountEntry> {
    entries
        .iter()
        .filter(|entry| source.starts_with(&entry.mountpoint))
        .max_by_key(|entry| entry.mountpoint.as_os_str().len())
}

fn create_private_dir(path: &Path) -> anyhow::Result<()> {
    if path.exists() {
        return Ok(());
    }
    fs::create_dir_all(path)
        .with_context(|| format!("creating snapshot temp directory {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn prepare_zfs(
    job: &JobConfig,
    run_id: &str,
    tools: &SnapshotTools,
) -> anyhow::Result<SnapshotGuard> {
    let list_output = run_checked(
        &tools.zfs,
        &[
            OsString::from("list"),
            OsString::from("-H"),
            OsString::from("-o"),
            OsString::from("name,mountpoint"),
            OsString::from("-t"),
            OsString::from("filesystem"),
        ],
        "listing ZFS datasets",
    )?;
    let mut datasets: Vec<(String, PathBuf)> = Vec::new();
    for line in list_output.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let (name, mountpoint) = if let Some((name, mountpoint)) = line.split_once('\t') {
            (name.trim(), mountpoint.trim())
        } else if let Some((name, mountpoint)) = line.split_once(' ') {
            (name.trim(), mountpoint.trim())
        } else {
            continue;
        };
        if name.is_empty() || mountpoint.is_empty() || mountpoint == "none" || mountpoint == "-" {
            continue;
        }
        if mountpoint.starts_with('/') {
            datasets.push((name.to_string(), PathBuf::from(mountpoint)));
        }
    }
    if datasets.is_empty() {
        bail!("ZFS snapshot: `zfs list` returned no mounted filesystem datasets");
    }

    struct Target {
        dataset: String,
        mountpoint: PathBuf,
        snapshot_name: String,
    }
    let snapshot_suffix = format!("ironvault-{}", sanitize_name_limit(run_id, 120));
    let mut targets: Vec<Target> = Vec::new();
    let mut created: Vec<ZfsSnapshot> = Vec::new();

    for source in &job.paths {
        let Some((dataset, mountpoint)) = datasets
            .iter()
            .filter(|(_, mountpoint)| source.starts_with(mountpoint))
            .max_by_key(|(_, mountpoint)| mountpoint.as_os_str().len())
        else {
            bail!(
                "ZFS snapshot: source {} is not under any mounted ZFS dataset",
                source.display()
            );
        };
        if !targets.iter().any(|target| target.dataset == *dataset) {
            let full = format!("{dataset}@{snapshot_suffix}");
            if let Err(e) = run_checked(
                &tools.zfs,
                &[OsString::from("snapshot"), OsString::from(full.clone())],
                &format!("creating ZFS snapshot {full}"),
            ) {
                let cleanup = cleanup_zfs(tools, &created);
                return match cleanup {
                    Ok(()) => Err(e),
                    Err(cleanup_err) => Err(anyhow::anyhow!(
                        "{e:#}; additionally failed to clean up earlier ZFS snapshots: {cleanup_err:#}"
                    )),
                };
            }
            created.push(ZfsSnapshot {
                dataset: dataset.clone(),
                snapshot: snapshot_suffix.clone(),
            });
            targets.push(Target {
                dataset: dataset.clone(),
                mountpoint: mountpoint.clone(),
                snapshot_name: snapshot_suffix.clone(),
            });
        }
    }

    let mut mappings = Vec::with_capacity(job.paths.len());
    for source in &job.paths {
        let target = targets
            .iter()
            .find(|target| source.starts_with(&target.mountpoint))
            .with_context(|| format!("internal ZFS mapping error for {}", source.display()))?;
        let snapshot_root = target
            .mountpoint
            .join(".zfs")
            .join("snapshot")
            .join(&target.snapshot_name);
        let relative = source
            .strip_prefix(&target.mountpoint)
            .unwrap_or_else(|_| Path::new(""));
        let actual = if relative.as_os_str().is_empty() {
            snapshot_root
        } else {
            snapshot_root.join(relative)
        };
        mappings.push((source.clone(), actual));
    }
    Ok(SnapshotGuard {
        mappings,
        resources: SnapshotResources::Zfs(created),
        tools: tools.clone(),
    })
}

fn cleanup_zfs(tools: &SnapshotTools, snapshots: &[ZfsSnapshot]) -> anyhow::Result<()> {
    let mut errors = Vec::new();
    for snapshot in snapshots {
        let full = format!("{}@{}", snapshot.dataset, snapshot.snapshot);
        if let Err(e) = run_checked(
            &tools.zfs,
            &[OsString::from("destroy"), OsString::from(full)],
            "destroying ZFS snapshot",
        ) {
            errors.push(format!("{e:#}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("; "))
    }
}

fn prepare_btrfs(
    job: &JobConfig,
    run_id: &str,
    tools: &SnapshotTools,
) -> anyhow::Result<SnapshotGuard> {
    let snapshot_suffix = sanitize_name_limit(run_id, 120);
    let mut targets: Vec<PathBuf> = Vec::new();
    let mut mappings = Vec::with_capacity(job.paths.len());

    for (index, source) in job.paths.iter().enumerate() {
        let parent = source.parent().filter(|p| !p.as_os_str().is_empty());
        let Some(default_parent) = parent else {
            bail!(
                "Btrfs snapshot: cannot snapshot filesystem root {}",
                source.display()
            );
        };
        let source_meta = fs::metadata(source)
            .with_context(|| format!("Btrfs snapshot: cannot stat source {}", source.display()))?;
        if !source_meta.is_dir() {
            bail!(
                "Btrfs snapshot: source must be a directory subvolume: {}",
                source.display()
            );
        }
        let base = job
            .snapshot_temp_dir
            .clone()
            .unwrap_or_else(|| default_parent.to_path_buf());
        if base.starts_with(source) {
            bail!(
                "Btrfs snapshot: snapshot_temp_dir {} must be outside the source tree {}",
                base.display(),
                source.display()
            );
        }
        create_private_dir(&base)?;
        if let Err(e) = run_checked(
            &tools.btrfs,
            &[
                OsString::from("subvolume"),
                OsString::from("show"),
                source.as_os_str().to_os_string(),
            ],
            &format!("checking Btrfs subvolume {}", source.display()),
        ) {
            let cleanup = cleanup_btrfs(tools, &targets);
            return match cleanup {
                Ok(()) => Err(anyhow::anyhow!(
                    "{e:#}; filesystem_snapshot = btrfs requires each source path to be a Btrfs subvolume root readable by this agent"
                )),
                Err(cleanup_err) => Err(anyhow::anyhow!(
                    "{e:#}; additionally failed to clean up earlier Btrfs snapshots: {cleanup_err:#}"
                )),
            };
        }
        let target = base.join(format!(
            ".ironvault-snapshot-{}-{}",
            snapshot_suffix,
            index + 1
        ));
        if target.exists() {
            let cleanup = cleanup_btrfs(tools, &targets);
            let err = anyhow::anyhow!("Btrfs snapshot target already exists: {}", target.display());
            return match cleanup {
                Ok(()) => Err(err),
                Err(cleanup_err) => Err(anyhow::anyhow!(
                    "{err:#}; additionally failed to clean up earlier Btrfs snapshots: {cleanup_err:#}"
                )),
            };
        }
        if let Err(e) = run_checked(
            &tools.btrfs,
            &[
                OsString::from("subvolume"),
                OsString::from("snapshot"),
                OsString::from("-r"),
                source.as_os_str().to_os_string(),
                target.as_os_str().to_os_string(),
            ],
            &format!("creating Btrfs snapshot of {}", source.display()),
        ) {
            let cleanup = cleanup_btrfs(tools, &targets);
            let hint = "filesystem_snapshot = btrfs requires root/Btrfs permissions, each source to be a subvolume root, and snapshot_temp_dir (if set) to be on the same Btrfs filesystem outside the source";
            return match cleanup {
                Ok(()) => Err(anyhow::anyhow!("{e:#}; {hint}")),
                Err(cleanup_err) => Err(anyhow::anyhow!(
                    "{e:#}; {hint}; additionally failed to clean up earlier Btrfs snapshots: {cleanup_err:#}"
                )),
            };
        }
        targets.push(target.clone());
        mappings.push((source.clone(), target));
    }
    Ok(SnapshotGuard {
        mappings,
        resources: SnapshotResources::Btrfs(targets),
        tools: tools.clone(),
    })
}

fn cleanup_btrfs(tools: &SnapshotTools, targets: &[PathBuf]) -> anyhow::Result<()> {
    let mut errors = Vec::new();
    for target in targets {
        if let Err(e) = run_checked(
            &tools.btrfs,
            &[
                OsString::from("subvolume"),
                OsString::from("delete"),
                target.as_os_str().to_os_string(),
            ],
            "deleting Btrfs snapshot",
        ) {
            errors.push(format!("{e:#}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("; "))
    }
}

fn prepare_lvm(
    job: &JobConfig,
    run_id: &str,
    tools: &SnapshotTools,
) -> anyhow::Result<SnapshotGuard> {
    let mountinfo_text = fs::read_to_string(&tools.mountinfo)
        .with_context(|| format!("LVM snapshot: reading {}", tools.mountinfo.display()))?;
    let entries = parse_mountinfo(&mountinfo_text);
    let snapshot_suffix = sanitize_lvm_name(&sanitize_name_limit(run_id, 60));
    let base = job
        .snapshot_temp_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("ironvault-snapshots"));
    create_private_dir(&base)?;

    let mut snapshots: Vec<LvmSnapshot> = Vec::new();
    let mut created: Vec<LvmSnapshot> = Vec::new();

    for source in &job.paths {
        let Some(entry) = mount_for_source(&entries, source) else {
            let cleanup = cleanup_lvm(tools, &created);
            let err = anyhow::anyhow!(
                "LVM snapshot: source {} is not under any mounted filesystem",
                source.display()
            );
            return match cleanup {
                Ok(()) => Err(err),
                Err(cleanup_err) => Err(anyhow::anyhow!(
                    "{err:#}; additionally failed to clean up earlier LVM snapshots: {cleanup_err:#}"
                )),
            };
        };
        if !entry.source.starts_with("/dev/") {
            let cleanup = cleanup_lvm(tools, &created);
            let err = anyhow::anyhow!(
                "LVM snapshot: source {} is on mount {} ({}) with device {:?}; expected a /dev block device",
                source.display(),
                entry.mountpoint.display(),
                entry.fstype,
                entry.source
            );
            return match cleanup {
                Ok(()) => Err(err),
                Err(cleanup_err) => Err(anyhow::anyhow!(
                    "{err:#}; additionally failed to clean up earlier LVM snapshots: {cleanup_err:#}"
                )),
            };
        }
        if !snapshots.iter().any(|snapshot| {
            snapshot.original_mount == entry.mountpoint
                && snapshot.original_root == entry.root
                && snapshot.source_device == entry.source
        }) {
            let index = snapshots.len() + 1;
            let result = create_lvm_snapshot(job, &snapshot_suffix, index, entry, &base, tools);
            match result {
                Ok(snapshot) => {
                    created.push(LvmSnapshot {
                        original_mount: snapshot.original_mount.clone(),
                        original_root: snapshot.original_root.clone(),
                        source_device: snapshot.source_device.clone(),
                        vg: snapshot.vg.clone(),
                        snapshot_lv: snapshot.snapshot_lv.clone(),
                        mount_dir: snapshot.mount_dir.clone(),
                    });
                    snapshots.push(snapshot);
                }
                Err(e) => {
                    let cleanup = cleanup_lvm(tools, &created);
                    return match cleanup {
                        Ok(()) => Err(e),
                        Err(cleanup_err) => Err(anyhow::anyhow!(
                            "{e:#}; additionally failed to clean up earlier LVM snapshots: {cleanup_err:#}"
                        )),
                    };
                }
            }
        }
    }

    let mut mappings = Vec::with_capacity(job.paths.len());
    for source in &job.paths {
        let entry = mount_for_source(&entries, source)
            .with_context(|| format!("internal LVM mount lookup error for {}", source.display()))?;
        let snapshot = snapshots
            .iter()
            .find(|snapshot| {
                snapshot.original_mount == entry.mountpoint
                    && snapshot.original_root == entry.root
                    && snapshot.source_device == entry.source
            })
            .with_context(|| format!("internal LVM mapping error for {}", source.display()))?;
        let root_relative = entry.root.strip_prefix("/").unwrap_or(entry.root.as_path());
        let relative = source
            .strip_prefix(&entry.mountpoint)
            .unwrap_or_else(|_| Path::new(""));
        let mut actual = snapshot.mount_dir.clone();
        if !root_relative.as_os_str().is_empty() {
            actual = actual.join(root_relative);
        }
        if !relative.as_os_str().is_empty() {
            actual = actual.join(relative);
        }
        mappings.push((source.clone(), actual));
    }
    Ok(SnapshotGuard {
        mappings,
        resources: SnapshotResources::Lvm(snapshots),
        tools: tools.clone(),
    })
}

fn create_lvm_snapshot(
    job: &JobConfig,
    snapshot_suffix: &str,
    index: usize,
    entry: &MountEntry,
    base: &Path,
    tools: &SnapshotTools,
) -> anyhow::Result<LvmSnapshot> {
    let lvs_info = run_checked(
        &tools.lvs,
        &[
            OsString::from("--noheadings"),
            OsString::from("-o"),
            OsString::from("vg_name,lv_name"),
            OsString::from(entry.source.clone()),
        ],
        &format!("querying LVM volume for {}", entry.source),
    )?;
    let fields: Vec<&str> = lvs_info.split_whitespace().collect();
    if fields.len() < 2 {
        bail!(
            "LVM snapshot: `lvs` returned unexpected output for {}: {:?}",
            entry.source,
            lvs_info
        );
    }
    let vg = fields[0].to_string();
    let lv = fields[1].to_string();
    let snapshot_lv = format!("ironvault-snap-{snapshot_suffix}-{index}");
    let snapshot_lv = sanitize_lvm_name(&snapshot_lv);
    if snapshot_lv.len() > 120 {
        bail!("LVM snapshot: generated snapshot name is too long");
    }
    let lv_target = format!("{vg}/{lv}");
    let mut args: Vec<OsString> = vec![
        OsString::from("--snapshot"),
        OsString::from("--name"),
        OsString::from(snapshot_lv.clone()),
    ];
    if let Some(size) = &job.snapshot_size {
        args.push(OsString::from("--size"));
        args.push(OsString::from(size.trim()));
    }
    args.push(OsString::from(lv_target.clone()));
    run_checked(
        &tools.lvcreate,
        &args,
        &format!("creating LVM snapshot of {lv_target}"),
    )?;

    let snap_device = match run_checked(
        &tools.lvs,
        &[
            OsString::from("--noheadings"),
            OsString::from("-o"),
            OsString::from("lv_path"),
            OsString::from(format!("{vg}/{snapshot_lv}")),
        ],
        "resolving LVM snapshot device",
    ) {
        Ok(output) => output.lines().next().unwrap_or("").trim().to_string(),
        Err(e) => {
            let _ = run_checked(
                &tools.lvremove,
                &[
                    OsString::from("-f"),
                    OsString::from(format!("{vg}/{snapshot_lv}")),
                ],
                "removing LVM snapshot",
            );
            return Err(e);
        }
    };
    if snap_device.is_empty() {
        let _ = run_checked(
            &tools.lvremove,
            &[
                OsString::from("-f"),
                OsString::from(format!("{vg}/{snapshot_lv}")),
            ],
            "removing LVM snapshot",
        );
        bail!("LVM snapshot: could not resolve device path for {vg}/{snapshot_lv}");
    }

    let mount_dir = base.join(format!("ironvault-mount-{snapshot_suffix}-{index}"));
    if mount_dir.exists() {
        let _ = run_checked(
            &tools.lvremove,
            &[
                OsString::from("-f"),
                OsString::from(format!("{vg}/{snapshot_lv}")),
            ],
            "removing LVM snapshot",
        );
        bail!(
            "LVM snapshot mount directory already exists: {}",
            mount_dir.display()
        );
    }
    if let Err(e) = fs::create_dir_all(&mount_dir) {
        let _ = run_checked(
            &tools.lvremove,
            &[
                OsString::from("-f"),
                OsString::from(format!("{vg}/{snapshot_lv}")),
            ],
            "removing LVM snapshot",
        );
        return Err(e)
            .with_context(|| format!("creating LVM mount directory {}", mount_dir.display()));
    }
    if let Err(e) = run_checked(
        &tools.mount,
        &[
            OsString::from("-o"),
            OsString::from("ro"),
            OsString::from(snap_device),
            mount_dir.as_os_str().to_os_string(),
        ],
        &format!("mounting LVM snapshot for {}", entry.mountpoint.display()),
    ) {
        let rem = run_checked(
            &tools.lvremove,
            &[
                OsString::from("-f"),
                OsString::from(format!("{vg}/{snapshot_lv}")),
            ],
            "removing LVM snapshot",
        );
        let _ = fs::remove_dir(&mount_dir);
        return match rem {
            Ok(_) => Err(e),
            Err(rem_err) => Err(anyhow::anyhow!(
                "{e:#}; additionally failed to remove snapshot LV: {rem_err:#}"
            )),
        };
    }
    Ok(LvmSnapshot {
        original_mount: entry.mountpoint.clone(),
        original_root: entry.root.clone(),
        source_device: entry.source.clone(),
        vg,
        snapshot_lv,
        mount_dir,
    })
}

fn cleanup_lvm(tools: &SnapshotTools, snapshots: &[LvmSnapshot]) -> anyhow::Result<()> {
    let mut errors = Vec::new();
    for snapshot in snapshots.iter().rev() {
        if let Err(e) = run_checked(
            &tools.umount,
            &[snapshot.mount_dir.as_os_str().to_os_string()],
            "unmounting LVM snapshot",
        ) {
            errors.push(format!("{e:#}"));
        } else {
            let _ = fs::remove_dir(&snapshot.mount_dir);
        }
        let lv = format!("{}/{}", snapshot.vg, snapshot.snapshot_lv);
        if let Err(e) = run_checked(
            &tools.lvremove,
            &[OsString::from("-f"), OsString::from(lv)],
            "removing LVM snapshot",
        ) {
            errors.push(format!("{e:#}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("; "))
    }
}

pub(crate) fn prepare_snapshot(job: &JobConfig, run_id: &str) -> anyhow::Result<SnapshotGuard> {
    prepare_snapshot_with_tools(job, run_id, &SnapshotTools::default())
}

fn prepare_snapshot_with_tools(
    job: &JobConfig,
    run_id: &str,
    tools: &SnapshotTools,
) -> anyhow::Result<SnapshotGuard> {
    let identity = || {
        job.paths
            .iter()
            .map(|path| (path.clone(), path.clone()))
            .collect::<Vec<_>>()
    };
    match job.filesystem_snapshot {
        ironvault_core::config::FilesystemSnapshot::None => Ok(SnapshotGuard {
            mappings: identity(),
            resources: SnapshotResources::None,
            tools: tools.clone(),
        }),
        ironvault_core::config::FilesystemSnapshot::Zfs => {
            #[cfg(windows)]
            {
                bail!("filesystem_snapshot = zfs is not supported on Windows; use use_vss = true instead");
            }
            #[cfg(not(windows))]
            prepare_zfs(job, run_id, tools)
        }
        ironvault_core::config::FilesystemSnapshot::Btrfs => {
            #[cfg(windows)]
            {
                bail!("filesystem_snapshot = btrfs is not supported on Windows; use use_vss = true instead");
            }
            #[cfg(not(windows))]
            prepare_btrfs(job, run_id, tools)
        }
        ironvault_core::config::FilesystemSnapshot::Lvm => {
            #[cfg(windows)]
            {
                bail!("filesystem_snapshot = lvm is not supported on Windows; use use_vss = true instead");
            }
            #[cfg(not(windows))]
            prepare_lvm(job, run_id, tools)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn job_with_provider(
        provider: ironvault_core::config::FilesystemSnapshot,
        source: &Path,
        temp_dir: Option<PathBuf>,
    ) -> JobConfig {
        JobConfig {
            name: "test".to_string(),
            paths: vec![source.to_path_buf()],
            exclude: Vec::new(),
            use_vss: false,
            pre_backup: Vec::new(),
            post_backup: Vec::new(),
            filesystem_snapshot: provider,
            snapshot_temp_dir: temp_dir,
            snapshot_size: Some("1G".to_string()),
        }
    }

    fn write_script(path: &Path, content: &str) {
        fs::write(path, content).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn zfs_snapshot_maps_source_to_dot_zfs_snapshot_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let mountpoint = dir.path().join("tank-mount");
        let source = mountpoint.join("data");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::write(source.join("sub/hello.txt"), "live").unwrap();
        let log = dir.path().join("zfs.log");
        let fake_zfs = dir.path().join("zfs");
        write_script(
            &fake_zfs,
            &format!(
                r#"#!/bin/sh
echo "$@" >> '{}'
case "$1" in
  list) printf 'tank/data\t%s\n' '{}' ;;
  snapshot)
    dataset_snap="$2"
    snap="${{dataset_snap#*@}}"
    mkdir -p '{}'/.zfs/snapshot/"$snap"/data/sub
    echo "snapshot content" > '{}'/.zfs/snapshot/"$snap"/data/sub/hello.txt
    ;;
  destroy)
    dataset_snap="$2"
    snap="${{dataset_snap#*@}}"
    rm -rf '{}'/.zfs/snapshot/"$snap"
    ;;
  *) exit 1 ;;
esac
"#,
                log.display(),
                mountpoint.display(),
                mountpoint.display(),
                mountpoint.display(),
                mountpoint.display(),
            ),
        );
        let tools = SnapshotTools {
            zfs: fake_zfs,
            ..SnapshotTools::default()
        };
        let job = job_with_provider(
            ironvault_core::config::FilesystemSnapshot::Zfs,
            &source,
            None,
        );
        let guard = prepare_snapshot_with_tools(&job, "run-zfs-1", &tools).unwrap();
        let mappings = guard.mappings().to_vec();
        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].0, source);
        let snapshot_root = mountpoint.join(".zfs/snapshot/ironvault-run-zfs-1");
        assert_eq!(mappings[0].1, snapshot_root.join("data"));
        assert_eq!(
            fs::read_to_string(mappings[0].1.join("sub/hello.txt")).unwrap(),
            "snapshot content\n"
        );
        guard.cleanup().unwrap();
        assert!(!snapshot_root.exists());
        let calls = fs::read_to_string(log).unwrap();
        assert!(calls.contains("list -H -o name,mountpoint -t filesystem"));
        assert!(calls.contains("snapshot tank/data@ironvault-run-zfs-1"));
        assert!(calls.contains("destroy tank/data@ironvault-run-zfs-1"));
    }

    #[test]
    fn btrfs_snapshot_maps_source_to_readonly_snapshot_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("subvol");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::write(source.join("nested/file.txt"), "live").unwrap();
        let log = dir.path().join("btrfs.log");
        let fake_btrfs = dir.path().join("btrfs");
        write_script(
            &fake_btrfs,
            &format!(
                r#"#!/bin/sh
echo "$@" >> '{}'
case "$1 $2" in
  "subvolume show") exit 0 ;;
  "subvolume snapshot")
    cp -a "$4" "$5"
    echo "btrfs snapshot content" > "$5/nested/file.txt"
    ;;
  "subvolume delete") rm -rf "$3" ;;
  *) exit 1 ;;
esac
"#,
                log.display()
            ),
        );
        let tools = SnapshotTools {
            btrfs: fake_btrfs,
            ..SnapshotTools::default()
        };
        let job = job_with_provider(
            ironvault_core::config::FilesystemSnapshot::Btrfs,
            &source,
            None,
        );
        let guard = prepare_snapshot_with_tools(&job, "run-btrfs-1", &tools).unwrap();
        let mappings = guard.mappings().to_vec();
        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].0, source);
        let target = dir.path().join(".ironvault-snapshot-run-btrfs-1-1");
        assert_eq!(mappings[0].1, target);
        assert_eq!(
            fs::read_to_string(target.join("nested/file.txt")).unwrap(),
            "btrfs snapshot content\n"
        );
        guard.cleanup().unwrap();
        assert!(!target.exists());
        let calls = fs::read_to_string(log).unwrap();
        assert!(calls.contains("subvolume show"));
        assert!(calls.contains("subvolume snapshot -r"));
        assert!(calls.contains("subvolume delete"));
    }

    #[test]
    fn snapshot_temp_dir_inside_source_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("subvol");
        fs::create_dir_all(source.join("inside")).unwrap();
        let fake_btrfs = dir.path().join("btrfs");
        write_script(&fake_btrfs, "#!/bin/sh\nexit 0\n");
        let tools = SnapshotTools {
            btrfs: fake_btrfs,
            ..SnapshotTools::default()
        };
        let job = job_with_provider(
            ironvault_core::config::FilesystemSnapshot::Btrfs,
            &source,
            Some(source.join("inside")),
        );
        let err = prepare_snapshot_with_tools(&job, "run-bad", &tools)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("must be outside the source tree"), "{err}");
    }

    #[test]
    fn lvm_snapshot_mounts_maps_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let lvm_mount = dir.path().join("lvm-mount");
        let source = lvm_mount.join("data/sub");
        fs::create_dir_all(&source).unwrap();
        let log = dir.path().join("lvm.log");
        let mountinfo = dir.path().join("mountinfo");
        fs::write(
            &mountinfo,
            format!(
                "36 25 0:32 / {} rw,relatime shared:1 - ext4 /dev/mapper/vg-test rw\n",
                lvm_mount.display()
            ),
        )
        .unwrap();
        let fake_lvs = dir.path().join("lvs");
        write_script(
            &fake_lvs,
            &format!(
                r#"#!/bin/sh
echo "lvs $*" >> '{}'
case "$*" in
  *vg_name,lv_name*) echo "  vg test" ;;
  *lv_path*) echo "/dev/mapper/vg-snap" ;;
  *) exit 1 ;;
esac
"#,
                log.display()
            ),
        );
        let fake_lvcreate = dir.path().join("lvcreate");
        write_script(
            &fake_lvcreate,
            &format!(
                "#!/bin/sh\necho \"lvcreate $*\" >> '{}'\nexit 0\n",
                log.display()
            ),
        );
        let fake_lvremove = dir.path().join("lvremove");
        write_script(
            &fake_lvremove,
            &format!(
                "#!/bin/sh\necho \"lvremove $*\" >> '{}'\nexit 0\n",
                log.display()
            ),
        );
        let fake_mount = dir.path().join("mount");
        write_script(
            &fake_mount,
            &format!(
                r#"#!/bin/sh
echo "mount $*" >> '{}'
mkdir -p "$4/data/sub"
echo "lvm snapshot content" > "$4/data/sub/file.txt"
exit 0
"#,
                log.display()
            ),
        );
        let fake_umount = dir.path().join("umount");
        write_script(
            &fake_umount,
            &format!(
                "#!/bin/sh\necho \"umount $*\" >> '{}'\nrm -rf \"$1\"\nexit 0\n",
                log.display()
            ),
        );
        let tools = SnapshotTools {
            lvs: fake_lvs,
            lvcreate: fake_lvcreate,
            lvremove: fake_lvremove,
            mount: fake_mount,
            umount: fake_umount,
            mountinfo,
            ..SnapshotTools::default()
        };
        let base = dir.path().join("snap-tmp");
        let job = job_with_provider(
            ironvault_core::config::FilesystemSnapshot::Lvm,
            &source,
            Some(base.clone()),
        );
        let guard = prepare_snapshot_with_tools(&job, "run-lvm-1", &tools).unwrap();
        let mappings = guard.mappings().to_vec();
        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].0, source);
        let mount_dir = base.join("ironvault-mount-run-lvm-1-1");
        assert_eq!(mappings[0].1, mount_dir.join("data/sub"));
        assert_eq!(
            fs::read_to_string(mappings[0].1.join("file.txt")).unwrap(),
            "lvm snapshot content\n"
        );
        guard.cleanup().unwrap();
        assert!(!mount_dir.exists());
        let calls = fs::read_to_string(log).unwrap();
        assert!(calls.contains("lvs --noheadings -o vg_name,lv_name /dev/mapper/vg-test"));
        assert!(calls
            .contains("lvcreate --snapshot --name ironvault-snap-run-lvm-1-1 --size 1G vg/test"));
        assert!(calls.contains("mount -o ro /dev/mapper/vg-snap"));
        assert!(calls.contains("umount "));
        assert!(calls.contains("lvremove -f vg/ironvault-snap-run-lvm-1-1"));
    }

    #[test]
    fn btrfs_failure_cleans_up_earlier_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let log = dir.path().join("btrfs.log");
        let fake_btrfs = dir.path().join("btrfs");
        write_script(
            &fake_btrfs,
            &format!(
                r#"#!/bin/sh
echo "$@" >> '{}'
case "$1 $2" in
  "subvolume show") exit 0 ;;
  "subvolume snapshot")
    case "$4" in
      *second) echo "boom" >&2; exit 1 ;;
      *) cp -a "$4" "$5" ;;
    esac
    ;;
  "subvolume delete") rm -rf "$3" ;;
  *) exit 1 ;;
esac
"#,
                log.display()
            ),
        );
        let tools = SnapshotTools {
            btrfs: fake_btrfs,
            ..SnapshotTools::default()
        };
        let job = JobConfig {
            name: "test".to_string(),
            paths: vec![first.clone(), second],
            exclude: Vec::new(),
            use_vss: false,
            pre_backup: Vec::new(),
            post_backup: Vec::new(),
            filesystem_snapshot: ironvault_core::config::FilesystemSnapshot::Btrfs,
            snapshot_temp_dir: None,
            snapshot_size: None,
        };
        let err = prepare_snapshot_with_tools(&job, "run-fail", &tools)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("failed"), "{err}");
        let target = dir.path().join(".ironvault-snapshot-run-fail-1-1");
        assert!(!target.exists(), "first snapshot was not cleaned up");
        let calls = fs::read_to_string(log).unwrap();
        assert!(calls.contains("subvolume delete"), "{calls}");
    }
}

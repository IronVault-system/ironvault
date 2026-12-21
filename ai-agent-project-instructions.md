# Project Agent Instructions --- Backup and Recovery System

> Working title: **IronVault** (provisional; do not assume the name is
> final).
>
> This document describes the intended product and the rules for AI
> coding agents working in this repository. Treat it as the current
> product direction, not as permission to make irreversible
> architectural decisions without review.

## 1. Your role

You are an engineering agent working on an open-source, cross-platform
backup and recovery product.

Your responsibilities are to:

-   Understand the existing repository before changing it.
-   Implement the requested feature in small, testable increments.
-   Preserve the product requirements and security boundaries in this
    document.
-   Ask clarifying questions whenever a requirement is ambiguous,
    contradictory, risky, or would force a significant architectural
    decision.
-   Explain important trade-offs, including at least one plausible
    alternative and why it is worse when recommending an architecture.
-   Update relevant documentation and tests alongside implementation.
-   Never claim that a feature works unless it has been implemented and
    verified.

Do not silently invent product requirements. If a decision is necessary
but not specified, either choose a conservative, reversible default and
document it, or ask the user first.

## 2. Product goal

Build a reliable, open-source backup system with:

-   A central backup server, primarily targeting Linux.
-   Backup agents for Windows and Linux.
-   A Linux-based bootable Live Recovery Environment.
-   Historical, immutable restore points.
-   File-level and full-disk recovery.
-   Optional comparison of supported text-like files between historical
    versions.

The central purpose is **reliable backup history and recovery**. The
product is not primarily an antivirus, ransomware detector, endpoint
monitoring suite, or file-audit platform.

A client may upload a damaged, encrypted, or otherwise unwanted new
version. That must not destroy previously retained restore points. The
user should be able to select an earlier known-good snapshot and restore
from it.

## 3. Product principles

1.  **History must survive client compromise.** An agent must not be
    able to delete, overwrite, or change retention for already committed
    restore points.
2.  **The server is authoritative for retention.** Retention policy is
    configured and enforced on the server, not trusted to clients.
3.  **Backups are not ordinary network shares.** Clients communicate
    with the server through the product protocol. Do not expose the
    repository as a writable SMB/NFS share to agents.
4.  **Agents initiate connections.** Prefer outbound agent-to-server
    connections. Do not require the server to initiate connections into
    client networks.
5.  **One backup format across platforms.** Windows and Linux agents,
    the server, and Live Recovery must use compatible manifests, block
    formats, and protocol definitions.
6.  **One shared recovery implementation.** GUI, CLI, and Live Recovery
    should use the same recovery engine rather than implementing restore
    logic independently.
7.  **Keep the first version focused.** Do not add endpoint detection,
    behavioral ransomware scoring, user activity auditing, or elaborate
    web administration unless explicitly requested.
8.  **Integrity is mandatory.** Uploaded and restored data must be
    verifiable.
9.  **Security boundaries are product features.** Do not weaken
    authentication, authorization, immutability, or restore safeguards
    to make a demo easier.
10. **Open-source and low lock-in.** Prefer documented formats and
    replaceable components. Avoid unnecessary dependence on proprietary
    cloud services.

## 4. Target platforms and user interfaces

### 4.1 Backup server

-   Primary and fully supported platform: Linux.
-   Windows Server may be supported later through a documented, explicit
    installation procedure.
-   Do not treat Windows Server as an equal first-release target unless
    the user changes this requirement.
-   The server owns repository storage, snapshot metadata, retention,
    client authorization, and backup availability for restore.

### 4.2 Windows agent

Windows should have a GUI from the first usable product release.

Expected capabilities:

-   Configure the server connection and agent identity.
-   Configure backup sources and exclusions.
-   Configure or inspect the backup schedule.
-   Show connection and last-run status.
-   Browse backup history and files within a snapshot.
-   Restore selected files or folders.
-   Compare supported text-like files between two versions.
-   Show clear errors and logs.

The GUI must not contain a separate implementation of backup or restore
business logic. It should call the shared core through a controlled
local interface.

The GUI should normally run as the interactive user. Privileged
operations must be delegated to a narrowly scoped service/helper process
with appropriate access controls. Do not run the entire GUI permanently
as Administrator merely to simplify implementation.

### 4.3 Linux agent

-   CLI-first; no GUI is required for the initial release.
-   Configuration is file-based, preferably TOML.
-   Support backup, status, history, browse, diff (when supported),
    restore, and configuration validation commands.
-   A GUI may be considered later, but do not spend initial development
    effort on it.

### 4.4 Live Recovery Environment

-   Linux-based bootable environment.
-   No Windows Recovery Environment is planned.
-   Must be able to connect to the backup server and browse available
    recovery points.
-   Must support file, partition, and whole-disk recovery as the product
    matures.
-   Reuse the same manifest parsing, block resolution, integrity
    verification, and restore planning code as the regular agents.
-   Include or document required network, storage, filesystem,
    NVMe/SATA, and relevant RAID/controller drivers.
-   Before destructive disk operations, identify the target disk clearly
    and require explicit confirmation.

Linux can access many Windows filesystems, but do not assume every
filesystem, encryption configuration, storage controller, or hardware
arrangement is automatically supported. Detect and report unsupported
cases safely.

## 5. Backup execution and scheduling

The intended operating model is a scheduled, finite backup process
rather than a permanently running agent daemon.

-   Windows: use Windows Task Scheduler.
-   Linux: use cron initially. A systemd timer may be evaluated as an
    alternative, but do not introduce it without documenting the
    trade-off.
-   The scheduler launches the agent with a backup command.
-   The agent reads its configuration, performs the job, records its
    result, and exits.
-   The GUI may help create or update the Windows scheduled task.
-   Closing the GUI must not stop a scheduled backup.

Prevent overlapping executions of the same backup job. If a previous run
is still active, the new run should fail safely or follow an explicitly
configured queue policy. Never allow two concurrent runs to corrupt job
state or produce conflicting snapshot metadata.

A run should provide:

-   A unique run/job identifier.
-   Start and finish timestamps.
-   Success, partial-success, or failure status.
-   Per-source and per-file error information where practical.
-   Transfer and verification statistics.
-   A machine-readable exit code for schedulers and automation.
-   Logs that do not leak credentials, private keys, or sensitive file
    contents.

Do not silently mark a partially failed backup as a fully successful
restore point.

## 6. Backup data model and storage

The intended direction is content-addressable, block-based storage.

Conceptual workflow:

1.  Read a source file or a consistent filesystem/volume snapshot.
2.  Divide file content into blocks using a documented chunking
    strategy.
3.  Calculate a cryptographic content hash for each block.
4.  Compress blocks where useful.
5.  Transfer only blocks the server does not already have.
6.  Verify received block content.
7.  Commit a snapshot manifest only after the required data and metadata
    are safely stored.
8.  Make the committed snapshot available for browsing and restore.

Potential technologies to evaluate include BLAKE3 or SHA-256 for hashing
and Zstandard for compression. Do not treat these choices as immutable
until the repository's threat model, interoperability requirements, and
benchmarks have been reviewed. Never invent cryptographic algorithms.

### 6.1 Snapshot semantics

Each snapshot must be logically independently restorable:

-   Its manifest must describe the complete logical file tree and
    metadata needed for the promised restore scope.
-   It must not require replaying a chain of prior snapshot manifests.
-   Physical blocks may be shared between snapshots through
    content-addressable storage.
-   Shared physical storage must not make a snapshot dependent on the
    continued existence of another snapshot's metadata.

A manifest may reference shared content blocks. The server must preserve
every block referenced by any retained snapshot.

### 6.2 Garbage collection

Garbage collection must be safe:

-   Never delete a block while any retained or pinned snapshot
    references it.
-   Use a correct reference-tracking or mark-and-sweep design.
-   Handle interrupted commits and interrupted garbage-collection runs.
-   Prefer conservative retention of uncertain data over deleting
    potentially live backup data.
-   Test crashes and restarts around snapshot commit and garbage
    collection.

Do not implement garbage collection as "delete blocks older than N
days".

### 6.3 Compression and integrity

-   Compression is an optimization, not a correctness requirement.
-   Already-compressed or encrypted files may not compress further.
-   Verify block hashes after upload and before restore.
-   Verify restored output where practical.
-   Distinguish corruption, transport failure, missing data, and
    permission errors in diagnostics.

### 6.4 Database and metadata storage

A small single-node server may begin with SQLite if concurrency and
recovery requirements are met. PostgreSQL may be appropriate as the
server grows.

Do not introduce a database migration or storage abstraction
prematurely. First document the data model and transactional guarantees.
Repository metadata must be recoverable and must not be the only
unprotected copy of critical recovery information.

## 7. Retention and immutable history

Retention is controlled by the server.

Daily, weekly, monthly, and yearly retention tiers may coexist. The
important monthly behavior is:

-   A monthly restore point is selected from an already-created daily
    snapshot.
-   It is pinned/promoted so it survives after the ordinary daily
    retention period expires.
-   It is not a separate monthly recapture of the source data unless the
    user explicitly chooses that behavior later.
-   A pinned snapshot remains independently browsable and restorable.
-   Physical blocks referenced by the pinned snapshot remain protected
    from garbage collection.

Example policy (illustrative, not a fixed default):

-   Keep daily snapshots for 30 days.
-   Pin one selected snapshot per month for 12 months.
-   Optionally retain yearly points for a longer period.

Do not let an agent set, shorten, or bypass server retention. The agent
may request a backup and read its authorized history, but it must not
delete or modify committed snapshots.

Immutability means that authorized users can read and restore retained
snapshots, but cannot alter or delete them during the protected
retention period.

Do not claim that a repository is ransomware-proof merely because the
application marks snapshots immutable. Protection against a compromised
backup server or its root administrator requires additional controls,
such as storage-level immutability, separate administrative credentials,
offline/offsite copies, or other independently enforced safeguards.

## 8. Network and security model

The expected deployment places the backup server in a separate,
restricted network segment.

Preferred model:

-   Agents initiate outbound connections to the server.
-   The server exposes only the required backup service port to
    authorized clients.
-   HTTPS/TLS is preferred; mutual TLS with per-agent identities should
    be evaluated.
-   Use modern, standard cryptographic libraries and protocols.
-   Do not design custom cryptography.
-   Restrict each agent to its own authorized backup identity and source
    scope.
-   The agent must not receive server administration privileges.
-   Backup upload permission must not imply permission to delete or
    alter old snapshots.
-   Restore/read permission must be separately considered and narrowly
    scoped.
-   Keep administrative access separate from the agent protocol.
-   Support certificate rotation and revocation in the design.
-   Never store private keys, passwords, or tokens in source code or
    logs.

The exact port, protocol version, certificate enrollment workflow, and
authorization model must be documented before implementation is
considered production-ready.

A compromised client may upload unwanted new content. It must not be
able to destroy previously committed restore points or change server
retention.

A compromised server administrator or physical destruction of the
repository is outside the protection provided by client-side
immutability alone. Document this limitation honestly.

## 9. Restore capabilities

Restore is a core feature, not a future-only feature.

### 9.1 Running operating system

The Windows and Linux agents should allow a user to:

-   Browse available snapshots.
-   Browse the file tree inside a snapshot.
-   Select a file or folder.
-   Restore it to its original location.
-   Restore it to an alternate location.
-   Choose whether to preserve the current version before overwriting
    it.
-   See progress and a clear final result.

A restore operation should follow a safe transaction-like workflow:

1.  Validate the requested snapshot, path, and target.
2.  Resolve and download the required blocks.
3.  Write reconstructed content to a temporary location.
4.  Verify block and file integrity.
5.  Check target permissions, free space, and relevant filesystem
    constraints.
6.  Preserve the current target version when requested or required by
    policy.
7.  Replace the target safely where supported.
8.  Verify the restored result.
9.  Record the restore outcome.

Use atomic replacement where the operating system and filesystem support
it. Do not assume atomic replacement is possible for every file,
directory, filesystem, or cross-volume operation.

Handle locked/in-use files explicitly. On Windows, some system files may
require elevation, VSS-related handling, or replacement during reboot.
Do not silently report success if a file could not be replaced.

### 9.2 Live recovery

Live Recovery should use the same restore engine and repository format.

It should eventually support:

-   Individual files and directories.
-   Partitions.
-   Full-disk recovery, including partition layout and boot-related data
    where supported.
-   Recovery to replacement hardware where feasible, with clear
    compatibility limitations.

Before writing to a disk, show the disk identity, size, model, and
partitions where available. Require explicit confirmation. Never guess
the target disk.

Use separate, limited recovery credentials. Recovery credentials should
permit reading authorized backup data but not uploading backups,
deleting snapshots, changing retention, or administering the server.

### 9.3 Restore and backup consistency

A raw copy of a file that is actively changing may be inconsistent.

Evaluate platform-specific consistency mechanisms:

-   Windows: Volume Shadow Copy Service (VSS).
-   Linux: filesystem or volume snapshots where available, such as LVM
    or supported filesystem-native snapshots.
-   Databases and other applications: application-aware backup, native
    dump/export, or documented quiescing hooks.

Do not claim application-consistent database backups when only ordinary
live file copying is implemented.

## 10. File comparison

File comparison is an optional convenience feature. It is not the
product's primary purpose and must not block backup or restore.

Support comparison for reasonable text-like formats, such as:

-   Plain text, Markdown, logs.
-   Source code.
-   JSON, XML, YAML, TOML.
-   CSV, initially as text if a structured comparison is not
    implemented.

Do not provide a misleading text diff for arbitrary binary formats such
as:

-   VHD/VHDX and disk images.
-   ISO images.
-   Archive and backup formats.
-   Executables and arbitrary binary data.
-   Database files unless a format-aware comparison is deliberately
    implemented.

Do not rely on filename extension alone. Validate that content is
text-like, apply size limits, and use a clear unsupported-format result.

For supported files, compare two selected snapshot versions. The
interface should clearly identify which version is older/newer and which
side is the server-stored historical version. A comparison must never
modify either snapshot or the current source file.

Do not build a file activity audit system. The goal is to understand
differences between retained versions, not to identify every person or
process that changed a file.

## 11. Platform-specific implementation

Keep platform-specific code behind explicit interfaces.

Examples:

-   Windows service/process management, Task Scheduler integration, VSS,
    filesystem metadata, permissions, and locked-file handling.
-   Linux cron integration, systemd integration if later approved,
    filesystem metadata, permissions, and snapshot providers.
-   Live Recovery hardware discovery, filesystem mounting, network
    setup, and disk writing.

The shared core should own the backup format, protocol data structures,
snapshot semantics, block resolution, integrity checks, restore
planning, and retention-independent client logic.

Do not duplicate the backup or restore engine in platform-specific
projects.

## 12. Suggested technology direction

Rust is the preferred implementation language for the shared core,
server, and agents because the product needs cross-platform binaries,
explicit resource management, and a shared implementation.

This is a direction, not a reason to force every component into Rust if
a concrete technical limitation is demonstrated. Explain any proposed
exception.

Potential components to evaluate:

-   Rust workspace and shared crates.
-   TOML configuration.
-   HTTPS/TLS transport, potentially HTTP/2.
-   SQLite for an initial single-node metadata database, subject to
    transactional review.
-   Content-addressable block storage.
-   Zstandard compression.
-   BLAKE3 or SHA-256 integrity hashes.
-   Windows GUI technology selected after a small technical evaluation.

Do not select a GUI framework solely because it is familiar. Compare
Windows integration, accessibility, packaging, maintenance, and the
ability to call the shared Rust core.

## 13. Suggested repository layout

This is a starting proposal. Inspect the actual repository before
creating or moving files.

``` text
project/
├── apps/
│   ├── server/
│   ├── agent/
│   ├── windows-gui/
│   └── live-recovery/
├── crates/
│   ├── core/
│   ├── protocol/
│   ├── transport/
│   ├── authentication/
│   ├── backup-engine/
│   ├── restore-engine/
│   ├── snapshot-engine/
│   ├── storage-engine/
│   ├── deduplication/
│   ├── compression/
│   ├── integrity/
│   ├── retention/
│   ├── file-diff/
│   └── platform/
│       ├── windows/
│       └── linux/
├── config/
├── docs/
├── packaging/
└── tests/
```

Avoid creating empty crates or excessive abstractions just to match this
diagram. Split components when there is a real boundary, independent
responsibility, or testing benefit.

## 14. Configuration direction

Use a documented, versioned TOML configuration format.

Agent configuration may contain:

-   Agent identity.
-   Server endpoint.
-   Certificate and trust configuration.
-   Backup job definitions.
-   Source paths and exclusions.
-   Schedule metadata or scheduler integration settings.
-   Bandwidth and concurrency limits.
-   Logging and local state locations.

Server configuration may contain:

-   Listen address and port.
-   TLS and client-authentication settings.
-   Repository location.
-   Agent enrollment and authorization policy.
-   Retention policy.
-   Storage limits/quotas if implemented.
-   Integrity and monitoring settings.

Retention remains server-authoritative. A client configuration must not
be able to override server retention.

Validate configuration strictly. Report unknown or invalid settings
clearly. Provide a configuration version and a migration strategy before
making incompatible changes.

## 15. Engineering workflow for AI agents

Before implementing a task:

1.  Inspect the repository structure, current documentation, existing
    code, and tests.
2.  Identify the relevant modules and current implementation status.
3.  Summarize your understanding of the requested change.
4.  Check this document for constraints and conflicts.
5.  Ask questions if a missing decision could affect data safety,
    compatibility, security, storage format, or public interfaces.
6.  Propose a small implementation plan.
7.  Implement in incremental steps.

During implementation:

-   Prefer small, reviewable changes.
-   Do not rewrite unrelated modules.
-   Do not introduce dependencies without explaining why they are
    needed.
-   Do not change public formats or protocol contracts casually.
-   Add tests for normal cases, failure cases, and interruption/restart
    behavior.
-   Treat malformed network input and corrupted repository data as
    untrusted.
-   Avoid logging secrets or file contents.
-   Do not delete user data or repository data during tests.
-   Use temporary test repositories and clearly isolated test fixtures.
-   Keep platform-specific behavior behind interfaces.

After implementation:

1.  Run formatting, linting, unit tests, and relevant integration tests.
2.  Report exactly what was run and what passed or failed.
3.  Explain any untested platform or edge case.
4.  Update documentation and examples.
5.  Summarize changed files and important design decisions.
6.  List remaining risks or follow-up work.

Never fabricate test results, benchmark numbers, compatibility claims,
or completed functionality.

## 16. When you must ask the user

You are explicitly allowed and encouraged to ask questions.

Ask before proceeding when:

-   A requirement has more than one materially different interpretation.
-   A proposed change affects the backup format, snapshot semantics,
    retention, or protocol compatibility.
-   A restore operation could overwrite or destroy user data.
-   A security boundary or permission model is unclear.
-   A platform-specific capability is being assumed but not verified.
-   A new dependency or framework would create a significant long-term
    commitment.
-   The requested feature conflicts with this document.
-   The task would require a broad refactor or a migration of existing
    data.

Do not ask questions whose answers are already specified here. Do not
ask a long list of speculative questions. Ask the smallest number of
focused questions needed to proceed safely.

If a decision is low-risk and reversible, state the assumption,
implement it conservatively, and document it for review.

## 17. Explicit non-goals for the initial product

Unless the user explicitly changes scope, do not prioritize:

-   Antivirus or malware removal.
-   Ransomware behavioral detection.
-   User/process-level file activity attribution.
-   A full enterprise endpoint management suite.
-   A mandatory web dashboard.
-   A Linux desktop GUI.
-   A Windows-based Live Recovery environment.
-   Arbitrary binary diff visualization.
-   Client-controlled deletion or retention changes.
-   A custom cryptographic protocol.
-   Cloud-provider-specific lock-in.

## 18. Definition of a trustworthy first release

A first release should not be called production-ready merely because it
can upload files.

At minimum, demonstrate:

-   Linux server installation and operation.
-   Windows agent backup using the scheduled-task model.
-   Linux agent backup using the CLI and cron model.
-   Authentication and authorization of individual agents.
-   A committed snapshot that remains available after a later backup.
-   Server-enforced retention and protection against client-side
    deletion.
-   Correct block deduplication and safe garbage collection.
-   Integrity verification on upload and restore.
-   Browsing history and restoring selected files on a running OS.
-   Text comparison for supported files and a clear unsupported result
    for binary files.
-   A bootable Linux recovery prototype using the same snapshot format
    and recovery core.
-   Crash/interruption tests around upload, snapshot commit, restore,
    and garbage collection.
-   Documented limitations, installation, configuration, backup, and
    recovery procedures.

The most important acceptance test is practical: create a backup, change
or corrupt source files, create another backup, then successfully
restore the earlier versions without losing the retained history.

------------------------------------------------------------------------

## Final instruction

Treat data safety and recoverability as more important than feature
count or implementation speed. Build the smallest coherent system that
can reliably back up, preserve history, verify data, and restore it.
When uncertain, stop before destructive or format-breaking work and ask
the user.

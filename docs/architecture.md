# Architecture and design decisions

## Components

- **`crates/core`** owns everything that must be shared across agents, server,
  GUI, and future Live Recovery:
  - format constants, hashing (`hash`), chunking (`chunk`), manifest types and
    validation (`manifest`),
  - repository storage, locking, atomic writes, commit, retention, GC
    (`store`), deterministic retention selection (`retention`),
  - backup scan/upload engine behind `BlockSink` (`backup`),
  - restore engine behind `BlockReader` (`restore`),
  - text-like diff engine (`diff`),
  - strict TOML config loading/validation (`config`).
- **`apps/server`** is a thin HTTPS layer (axum + rustls) over `core::store`,
  adding authentication/authorization and server-side retention triggers.
  Admin commands run locally in the server CLI.
- **`apps/agent`** is a CLI wrapper around the shared backup/restore/diff
  engines, an HTTPS client, job locks, and local run reports.

Platform-specific logic (mode/mtime extraction, symlink handling) is isolated
behind `cfg(unix)`/`cfg(not(unix))` helpers so a Windows agent can supply its
own metadata and locked-file/VSS behavior without duplicating the engine.

## Data safety properties

1. **Immutable committed history.** Agents have no API to modify/delete
   snapshots or change retention. Snapshots appear atomically via rename.
2. **Independent snapshots.** Manifests contain the full tree and never
   reference other manifests. Shared blocks are reference-counted implicitly
   by mark-and-sweep scanning all committed manifests.
3. **Safe GC.** GC holds an exclusive repository lock, validates all
   manifests, aborts on any corrupt manifest, and only deletes unreferenced
   blocks. Interrupted commits/GC leave safe states.
4. **Integrity.** SHA-256 verified on upload, on server read, on client
   download (restore/diff), whole-file hash and size verified before atomic
   replacement. Corrupt/blocked restores leave the existing target untouched
   and clean up temp files.
5. **Safe restore targets.** Snapshot paths validated; restore rejects
   existing symlinks in intermediate path components to prevent escaping the
   target root; overwriting requires explicit `--overwrite`; overwritten files
   are preserved by default as `<name>.ironvault-backup-<timestamp>`.
6. **Overlap prevention.** Each agent job holds an exclusive lock file for the
   duration of a run; a concurrent run of the same job fails safely.
7. **Partial backups are explicit.** Per-file/source errors produce a
   `partial` snapshot and are recorded in the run report; exit code 2.

## Alternatives considered

- **SQLite metadata DB now vs. filesystem manifests first.**
  Chosen: filesystem manifests + advisory lock. It keeps the first increment
  small, crash-safe, inspectable, and avoids premature schema/migration work.
  Alternative: SQLite (better for concurrent queries and large snapshot
  counts) — appropriate once server scale requires indexed metadata. Trade-off:
  listing snapshots parses JSON files and GC scans every manifest; acceptable
  for a single-node initial system.
- **BLAKE3 vs. SHA-256.**
  Chosen: SHA-256 for ubiquitous tooling/verification and simple library
  support. BLAKE3 is faster and parallelizable; revisit after benchmarks and
  format review. Hashing is centralized so migration can be versioned.
- **TLS credentials plus optional mTLS.**
  Chosen: HTTPS with per-agent bearer tokens stored hashed or Argon2id password
  hashes and separate `backup`/`read`/`admin` scopes, plus optional mTLS: a
  server `client_ca_file` requires CA-signed client certificates, admin CLI
  `issue-client-cert` handles issuance/rotation steps, and
  `revoked_client_cert_sha256` rejects revoked DER fingerprints at handshake.
  The optional embedded configuration web UI (`/ui/`) uses only the `admin`
  scope with HTTP Basic login/password over HTTPS, keeps no server-side
  sessions, and atomically writes validated `server.toml` changes; agent and
  retention changes apply immediately, `[server]` changes still require a
  restart, and config saves/reloads append JSON-line audit events. Basic login
  failures are rate-limited per login in memory, and admin `reload`/Unix
  `SIGHUP` can reload agents/retention from disk. The UI cannot mutate
  snapshots. This avoids building an online enrollment protocol now;
  CRL/OCSP, TLS hot reload, and automatic rotation remain follow-up work.
- **Whole-file manifests vs. incremental parent-snapshot chains.**
  Chosen: complete manifest per snapshot (independent restore, no chain
  corruption). Trade-off: larger manifests for huge trees; mitigated later by
  deduplicating manifests or chunking manifest storage if needed.
- **Deterministic retention vs. explicit pin records.**
  Chosen: policy selects monthly/yearly pins from existing complete snapshots
  by timestamp, avoiding mutable pin state that could be lost or corrupted.
  Trade-off: a newer snapshot later in the same month can become the pin; if
  explicit "pin this snapshot forever" is needed, add server-side pin records.
- **Compress on agent vs. server.**
  Chosen: agents upload plaintext blocks after local hash; server verifies hash
  then compresses. Simplifies integrity verification and lets storage policy
  change without affecting agents. Trade-off: higher upload bandwidth for
  compressible data; can add optional client-side compression negotiation later.

## Testing strategy

- Core unit tests cover hashing vectors, chunk determinism/bounded sizes/dedup
  behavior on insertion, manifest roundtrip/validation, retention tiers,
  block dedup/corruption detection, commit atomicity/error paths, GC
  correctness (shared blocks, orphan cleanup, corrupt manifest abort,
  simulated interrupted commit), concurrent writes, backup scanning/exclusions,
  restore roundtrip/overwrite/preservation/corruption/symlink-escape, text
  detection, diff output, and config validation.
- Server API integration test starts a real TLS server on an ephemeral port
  and checks authentication, scopes, hash verification, dedup, spoofing,
  missing blocks, commit, listing isolation, snapshot-scoped block access,
  malformed JSON, path traversal handling, and the web configuration UI/admin
  API (static assets/CSP, admin-scope enforcement, secret redaction, atomic
  config save, invalid-update rejection, live agent/retention apply, audit log
  output, Basic-login rate limiting/lockout, admin reload endpoint, and SIGHUP
  reload of agent credentials with audit event).
- Agent end-to-end test spawns the real server, drives the compiled agent CLI
  through backup → change/corrupt → backup → diff → alternate restore →
  original restore with preservation, and checks exit codes, config validation,
  and absence of token leakage in output. Additional e2e tests cover pre/post
  hooks (ordering, environment, pre-hook abort with post cleanup, post-hook
  partial result), and agent-ops tests cover ZFS/Btrfs/LVM snapshot provider
  command mapping/cleanup using injected fake tools.
- Docker test runs the same suite inside `rust:1-slim-bookworm` via
  `./scripts/docker-test.sh`.

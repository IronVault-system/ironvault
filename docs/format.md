# Backup format and repository layout (v1)

Format version: **1**.

## Repository on-disk layout

```text
repository/
  .lock                    advisory lock serializing mutating operations
  blocks/<aa>/<hash>       Zstandard-compressed content block
  snapshots/<id>.json      committed snapshot manifest (immutable)
  tmp/                     staging files for atomic writes
```

- Block file name is the lowercase hex SHA-256 of the **uncompressed** block.
- Two-character prefix directory `<aa>` shards blocks.
- Blocks are compressed with Zstandard (level 3 currently). Compression is not
  part of manifest semantics; readers verify the hash after decompression.
- Snapshot ID: `YYYYMMDDTHHMMSSZ-<16 hex random>` assigned by the server at
  commit time. Server time is authoritative; agents cannot choose the ID or
  timestamp.
- Manifests are UTF-8 JSON and are never modified after commit.

## Chunking

- Algorithm: FastCDC 2020 (via the `fastcdc` crate, default normalization).
- Parameters: minimum 64 KiB, average 256 KiB, maximum 1 MiB.
- Chunking is content-defined so insertions/deletions only disturb nearby
  chunks and deduplication remains effective.
- Chunks are processed in file order. Empty files have no blocks and content
  hash = SHA-256 of empty bytes.

## Hashing

- Algorithm: SHA-256, lowercase hex (64 characters), for blocks and whole-file
  content hashes.
- Whole-file `content_hash` is computed over the concatenation of the file's
  blocks (plaintext).
- Block hashes are verified on upload, on download (server and client), and
  before writing during restore. Whole-file size and hash are verified during
  restore and diff.

## Snapshot manifest (JSON)

```json
{
  "format_version": 1,
  "snapshot_id": "20261220T120000Z-0a1b2c3d4e5f6071",
  "agent_id": "laptop",
  "job": "home-docs",
  "created_at": "2026-12-20T12:00:00.123456Z",
  "status": "complete",
  "entries": [
    {
      "kind": "dir",
      "path": "home/alice/docs",
      "mode": 493,
      "mtime": 1797000000
    },
    {
      "kind": "file",
      "path": "home/alice/docs/report.txt",
      "size": 5,
      "content_hash": "<sha256 hex>",
      "blocks": [
        { "hash": "<sha256 hex>", "size": 5 }
      ],
      "mode": 420,
      "mtime": 1797000000
    },
    {
      "kind": "symlink",
      "path": "home/alice/docs/current",
      "target": "report.txt"
    }
  ]
}
```

Field notes:

- `created_at` is RFC 3339 UTC assigned by the server; the current
  implementation emits microsecond precision so commit ordering stays
  deterministic within the same second.
- `status`: `complete` or `partial`. `partial` means at least one source/file
  could not be captured (details are in the agent's local run report). A
  partial backup is never reported as fully successful.
- Entry kinds: `dir`, `file`, `symlink`, `disk_image`.
  - `disk_image` entries store raw block-device/disk images as ordered
    content blocks with `device`, `size`, `content_hash`, optional
    `sector_size`/`model`/`serial`, and optional `partitions`
    (`name`, `start_sector`, `sector_count`, `number`). They restore through
    the Live Recovery `restore-disk` workflow, not the regular file restore
    engine.
- Paths are snapshot-relative, `/` separated, no leading/trailing slash, no
  `.`/`..` components, no NUL, backslash, `:` or control characters. They are
  derived from absolute source paths with the leading `/` removed on Unix
  (`/home/u/docs/a` -> `home/u/docs/a`), so restoring to the original location
  joins `/` with the path. On Windows, the drive letter becomes the first
  component (`C:\Users\alice\docs\a` -> `C/Users/alice/docs/a`); restoring to
  the original location maps that first component back to the drive root
  (`C:\Users\alice\docs\a`), while restoring under `--to <dir>` appends the
  full snapshot path (`<dir>\C\Users\alice\docs\a`). UNC/verbatim Windows
  paths are not supported yet.
- `file.blocks` is the ordered list of block references. Sum of block sizes
  must equal `size`; each block size is > 0 and <= 1 MiB.
- Mode/mtime are optional (`mode` is Unix permission bits on Unix agents).
- Manifests contain the complete logical tree for the snapshot; they never
  reference other manifests. Physical blocks may be shared between snapshots
  by content hash.

## Commit semantics

1. Agent uploads missing blocks (server verifies hash, stores atomically,
   deduplicates existing blocks).
2. Agent posts a manifest draft. Server validates identity, format, paths, and
   that every referenced block exists.
3. Under the repository exclusive lock, server assigns `snapshot_id` and
   `created_at`, writes the manifest to `tmp/`, fsyncs, and renames it into
   `snapshots/`.
4. Committed snapshot is immediately browsable/restorable. Server then applies
   the retention policy.

Interrupted commit: temp files may remain (cleaned by GC), but no partial
manifest appears. If GC removes an unreferenced block between upload and
commit, commit fails safely with a missing-block error.

## Garbage collection

Mark-and-sweep under the repository exclusive lock:

1. Read and validate every manifest in `snapshots/`. Any parse/validation
   failure aborts GC (conservative: delete nothing).
2. Mark all block hashes referenced by all remaining manifests.
3. Delete block files not in the mark set; delete stale files in `tmp/`.

GC is never age-based and never deletes blocks referenced by any retained
snapshot. Safe against interruption: repeated GC completes cleanup.

## Retention (server-authoritative)

Policy fields in server config: `daily_days` (default 30),
`monthly_months` (default 12), `yearly_years` (default 0).

Selection at time `now`:

- Keep every snapshot whose `created_at` is within the last `daily_days` days.
  Snapshots with future timestamps or unparseable timestamps are kept
  conservatively.
- For each of the last `monthly_months` calendar months, keep the latest
  **complete** snapshot created in that month (pin/promote from an existing
  snapshot; no recapture). This protects one restore point per month after the
  daily window expires.
- For each of the last `yearly_years` calendar years, keep the latest complete
  snapshot created in that year.
- Everything else is deleted by `enforce-retention` (and automatically after
  commits by the server). Blocks become reclaimable by GC.

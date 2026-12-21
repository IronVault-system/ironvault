//! On-disk repository storage.
//!
//! Layout under the repository root:
//!
//! ```text
//! repository/
//!   .lock              advisory lock serializing commits, GC, and retention
//!   blocks/ab/<hash>   zstd-compressed content-addressed blocks
//!   snapshots/<id>.json committed snapshot manifests (JSON)
//!   tmp/               staging area for atomic writes
//! ```
//!
//! Safety properties:
//!
//! * Blocks are written to `tmp/`, fsynced, and atomically renamed into
//!   `blocks/`. Existing blocks are never overwritten.
//! * A snapshot manifest is written only after every referenced block exists
//!   and is verified, and appears atomically via rename. An interrupted commit
//!   leaves either no manifest or a complete manifest.
//! * Commit, block writes, garbage collection, and retention enforcement hold
//!   an exclusive lock on `.lock`, so GC can never delete a block that a
//!   concurrent commit is referencing. If GC removes a stale unreferenced
//!   block that a slow client intended to reference, the client's commit fails
//!   safely with a missing-block error and the client can retry the upload.
//! * Garbage collection marks blocks from every committed manifest before
//!   sweeping. Any manifest read/parse failure aborts GC rather than deleting
//!   potentially referenced data.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use rand::RngCore;
use serde::Serialize;

use crate::error::{Error, Result};
use crate::hash::sha256_hex;
use crate::manifest::{Manifest, ManifestDraft};
use crate::retention::snapshots_to_delete;

const ZSTD_LEVEL: i32 = 3;
/// Magic prefix for encrypted block files: "IVB1" + 24-byte nonce + ciphertext.
pub const ENCRYPTED_BLOCK_MAGIC: &[u8; 4] = b"IVB1";
const XNONCE_LEN: usize = 24;
pub const ENCRYPTION_KEY_BYTES: usize = 32;

#[derive(Clone)]
pub struct Repository {
    root: PathBuf,
    key: Option<[u8; ENCRYPTION_KEY_BYTES]>,
}

impl std::fmt::Debug for Repository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repository")
            .field("root", &self.root)
            .field("key", &self.key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

struct RepoLock {
    file: File,
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GcStats {
    pub snapshots_scanned: u64,
    pub referenced_blocks: u64,
    pub blocks_total: u64,
    pub blocks_kept: u64,
    pub blocks_deleted: u64,
    pub bytes_deleted: u64,
    pub temp_files_removed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReencryptStats {
    pub blocks_rewritten: u64,
    pub bytes_written: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MirrorStats {
    pub snapshots_total: u64,
    pub snapshots_copied: u64,
    pub blocks_copied: u64,
    pub bytes_copied: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetentionOutcome {
    pub deleted_snapshots: Vec<String>,
    pub kept_snapshots: u64,
}

impl Repository {
    /// Open a repository, creating the directory structure if missing.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        Self::open_with_key(root, None)
    }

    /// Open a repository with an optional 32-byte encryption-at-rest key.
    ///
    /// When a key is configured, new blocks are compressed and then encrypted
    /// with XChaCha20-Poly1305 using a fresh random 24-byte nonce per block
    /// and the `IVB1` magic prefix. Reading an encrypted block without the key
    /// (or with the wrong key) fails; reading a plaintext block while a key is
    /// configured is also refused to prevent silent downgrade.
    pub fn open_with_key(
        root: impl Into<PathBuf>,
        key: Option<[u8; ENCRYPTION_KEY_BYTES]>,
    ) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("blocks"))?;
        fs::create_dir_all(root.join("snapshots"))?;
        fs::create_dir_all(root.join("tmp"))?;
        Ok(Self { root, key })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn is_encrypted(&self) -> bool {
        self.key.is_some()
    }

    fn lock_path(&self) -> PathBuf {
        self.root.join(".lock")
    }

    fn blocks_dir(&self) -> PathBuf {
        self.root.join("blocks")
    }

    fn snapshots_dir(&self) -> PathBuf {
        self.root.join("snapshots")
    }

    fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    fn open_lock_file(&self) -> Result<File> {
        let path = self.lock_path();
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o666);
        }
        let file = options.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The lock file lives inside the repository directory. Make it
            // writable by both the service user and root-run admin CLIs
            // (verify/list/gc/...), regardless of which account created it, so
            // an admin command cannot leave a root-owned 0644 .lock behind
            // that later blocks the service.
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o666));
        }
        Ok(file)
    }

    fn lock_exclusive(&self) -> Result<RepoLock> {
        let file = self.open_lock_file()?;
        file.lock_exclusive()
            .map_err(|e| Error::Lock(format!("failed to lock repository: {e}")))?;
        Ok(RepoLock { file })
    }

    fn lock_shared(&self) -> Result<RepoLock> {
        let file = self.open_lock_file()?;
        file.lock_shared()
            .map_err(|e| Error::Lock(format!("failed to lock repository: {e}")))?;
        Ok(RepoLock { file })
    }

    fn block_path(&self, hash: &str) -> PathBuf {
        self.blocks_dir().join(&hash[..2]).join(hash)
    }

    pub fn has_block(&self, hash: &str) -> bool {
        if !crate::hash::is_valid_hash(hash) {
            return false;
        }
        self.block_path(hash).is_file()
    }

    /// Store a block after verifying its hash. Returns `true` if the block was
    /// newly stored, `false` if an identical block already existed.
    pub fn put_block(&self, expected_hash: &str, data: &[u8]) -> Result<bool> {
        crate::hash::validate_hash(expected_hash)?;
        if data.is_empty() || data.len() > crate::chunk::MAX_CHUNK_SIZE_USIZE {
            return Err(Error::InvalidManifest(format!(
                "invalid block size: {} bytes",
                data.len()
            )));
        }
        let actual = sha256_hex(data);
        if actual != expected_hash {
            return Err(Error::HashMismatch {
                what: "block upload".to_string(),
                expected: expected_hash.to_string(),
                actual,
            });
        }
        let _lock = self.lock_exclusive()?;
        let path = self.block_path(expected_hash);
        if path.is_file() {
            // Content-addressed: an existing block with this hash is treated
            // as already stored (no overwrite).
            return Ok(false);
        }
        let stored = encode_block_bytes(self.key.as_ref(), data)?;
        let parent = path.parent().expect("block path has parent");
        fs::create_dir_all(parent)?;
        let tmp_path = self.tmp_dir().join(format!("blk-{}", random_hex(8)));
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            f.write_all(&stored)?;
            // Durability is deferred to snapshot commit (or manifest import):
            // fsyncing every content-addressed block and directory on upload
            // serializes large backups behind storage flush latency. Blocks
            // are marked durable together with their directory entries before
            // a manifest referencing them becomes visible.
        }
        if let Err(e) = fs::rename(&tmp_path, &path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        Ok(true)
    }

    fn sync_referenced_blocks(&self, entries: &[crate::manifest::Entry]) -> Result<()> {
        let mut files: HashSet<PathBuf> = HashSet::new();
        let mut dirs: HashSet<PathBuf> = HashSet::new();
        for entry in entries {
            if let crate::manifest::Entry::File { blocks, .. }
            | crate::manifest::Entry::DiskImage { blocks, .. } = entry
            {
                for block in blocks {
                    let path = self.block_path(&block.hash);
                    if let Some(parent) = path.parent() {
                        dirs.insert(parent.to_path_buf());
                    }
                    files.insert(path);
                }
            }
        }
        for path in files {
            if let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) {
                file.sync_all()?;
            }
        }
        for dir in dirs {
            sync_dir(&dir);
        }
        Ok(())
    }

    /// Read and verify a block, returning its uncompressed bytes.
    pub fn get_block(&self, hash: &str) -> Result<Vec<u8>> {
        crate::hash::validate_hash(hash)?;
        let _lock = self.lock_shared()?;
        self.read_block_locked(hash)
    }

    fn read_block_locked(&self, hash: &str) -> Result<Vec<u8>> {
        let path = self.block_path(hash);
        let stored = match fs::read(&path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::BlockNotFound(hash.to_string()))
            }
            Err(e) => return Err(e.into()),
        };
        self.decode_stored_block(hash, &stored)
    }

    fn decode_stored_block(&self, hash: &str, stored: &[u8]) -> Result<Vec<u8>> {
        let compressed = if stored.starts_with(ENCRYPTED_BLOCK_MAGIC) {
            let Some(key) = &self.key else {
                return Err(Error::CorruptBlock(format!(
                    "{hash}: block is encrypted but no encryption_key_file is configured"
                )));
            };
            decrypt_block(key, stored).map_err(|e| Error::CorruptBlock(format!("{hash}: {e}")))?
        } else if self.key.is_some() {
            return Err(Error::CorruptBlock(format!(
                "{hash}: block is not encrypted but repository encryption is enabled"
            )));
        } else {
            stored.to_vec()
        };
        let data = zstd::stream::decode_all(&compressed[..])
            .map_err(|e| Error::CorruptBlock(format!("{hash}: decompression failed: {e}")))?;
        let actual = sha256_hex(&data);
        if actual != hash {
            return Err(Error::HashMismatch {
                what: format!("stored block {hash}"),
                expected: hash.to_string(),
                actual,
            });
        }
        Ok(data)
    }

    /// Check whether a block exists (without reading it).
    pub fn block_exists(&self, hash: &str) -> Result<bool> {
        crate::hash::validate_hash(hash)?;
        let _lock = self.lock_shared()?;
        Ok(self.block_path(hash).is_file())
    }

    fn new_snapshot_id(&self, now: DateTime<Utc>) -> String {
        loop {
            let id = format!("{}-{}", now.format("%Y%m%dT%H%M%SZ"), random_hex(8));
            if !self.snapshots_dir().join(format!("{id}.json")).exists() {
                return id;
            }
        }
    }

    /// Commit a manifest draft: verify all referenced blocks exist, assign the
    /// snapshot ID and authoritative server timestamp, and atomically write
    /// the manifest.
    pub fn commit(&self, draft: ManifestDraft) -> Result<Manifest> {
        self.commit_at(draft, Utc::now())
    }

    pub fn commit_at(&self, draft: ManifestDraft, now: DateTime<Utc>) -> Result<Manifest> {
        draft.validate()?;
        let _lock = self.lock_exclusive()?;
        for entry in &draft.entries {
            if let crate::manifest::Entry::File { blocks, path, .. }
            | crate::manifest::Entry::DiskImage { blocks, path, .. } = entry
            {
                for block in blocks {
                    if !self.block_path(&block.hash).is_file() {
                        return Err(Error::BlockNotFound(format!(
                            "{} (referenced by {path})",
                            block.hash
                        )));
                    }
                }
            }
        }
        self.sync_referenced_blocks(&draft.entries)?;
        let snapshot_id = self.new_snapshot_id(now);
        // Microsecond precision keeps commit ordering deterministic even when
        // multiple snapshots are committed within the same second.
        let created_at = now.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let manifest = Manifest::from_draft(draft, snapshot_id.clone(), created_at);
        manifest.validate()?;
        let bytes = serde_json::to_vec_pretty(&manifest)?;
        let tmp_path = self.tmp_dir().join(format!("snap-{}.json", random_hex(8)));
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        let final_path = self.snapshots_dir().join(format!("{snapshot_id}.json"));
        if let Err(e) = fs::rename(&tmp_path, &final_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        sync_dir(&self.snapshots_dir());
        Ok(manifest)
    }

    /// Check whether a committed snapshot manifest file exists (cheap stat).
    pub fn snapshot_exists(&self, snapshot_id: &str) -> bool {
        validate_snapshot_id(snapshot_id).is_ok()
            && self
                .snapshots_dir()
                .join(format!("{snapshot_id}.json"))
                .is_file()
    }

    /// Load and validate one manifest.
    pub fn get_manifest(&self, snapshot_id: &str) -> Result<Manifest> {
        validate_snapshot_id(snapshot_id)?;
        let _lock = self.lock_shared()?;
        self.read_manifest_locked(snapshot_id)
    }

    fn read_manifest_locked(&self, snapshot_id: &str) -> Result<Manifest> {
        let path = self.snapshots_dir().join(format!("{snapshot_id}.json"));
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::SnapshotNotFound(snapshot_id.to_string()))
            }
            Err(e) => return Err(e.into()),
        };
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| {
            Error::InvalidManifest(format!("snapshot {snapshot_id} is unreadable: {e}"))
        })?;
        if manifest.snapshot_id != snapshot_id {
            return Err(Error::InvalidManifest(format!(
                "snapshot file {snapshot_id} contains mismatched id {}",
                manifest.snapshot_id
            )));
        }
        manifest.validate()?;
        Ok(manifest)
    }

    fn read_all_manifests_locked(&self) -> Result<Vec<Manifest>> {
        let mut manifests = Vec::new();
        let dir = fs::read_dir(self.snapshots_dir())?;
        for entry in dir {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            let id = name.strip_suffix(".json").unwrap_or(&name).to_string();
            validate_snapshot_id(&id).map_err(|_| {
                Error::InvalidManifest(format!("unexpected file in snapshots directory: {name}"))
            })?;
            manifests.push(self.read_manifest_locked(&id)?);
        }
        manifests.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.snapshot_id.cmp(&b.snapshot_id))
        });
        Ok(manifests)
    }

    /// List all committed snapshot manifests, sorted by commit time.
    pub fn list_manifests(&self) -> Result<Vec<Manifest>> {
        let _lock = self.lock_shared()?;
        self.read_all_manifests_locked()
    }

    /// Delete snapshot manifests not kept by the retention policy. Blocks are
    /// not touched here; run [`Repository::gc`] to reclaim unreferenced blocks.
    pub fn enforce_retention(
        &self,
        policy: &crate::retention::RetentionPolicy,
        now: DateTime<Utc>,
    ) -> Result<RetentionOutcome> {
        policy.validate()?;
        let _lock = self.lock_exclusive()?;
        let manifests = self.read_all_manifests_locked()?;
        let delete = snapshots_to_delete(&manifests, policy, now);
        for id in &delete {
            let path = self.snapshots_dir().join(format!("{id}.json"));
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        if !delete.is_empty() {
            sync_dir(&self.snapshots_dir());
        }
        let kept_snapshots = manifests.len().saturating_sub(delete.len()) as u64;
        Ok(RetentionOutcome {
            deleted_snapshots: delete,
            kept_snapshots,
        })
    }

    /// Mark-and-sweep garbage collection of unreferenced blocks, plus cleanup
    /// of stale temporary files.
    pub fn gc(&self) -> Result<GcStats> {
        let _lock = self.lock_exclusive()?;
        let manifests = self.read_all_manifests_locked()?;
        let mut referenced: HashSet<String> = HashSet::new();
        for manifest in &manifests {
            referenced.extend(manifest.block_hashes());
        }

        let mut stats = GcStats {
            snapshots_scanned: manifests.len() as u64,
            referenced_blocks: referenced.len() as u64,
            blocks_total: 0,
            blocks_kept: 0,
            blocks_deleted: 0,
            bytes_deleted: 0,
            temp_files_removed: 0,
        };

        let blocks_dir = self.blocks_dir();
        if blocks_dir.exists() {
            for sub in fs::read_dir(&blocks_dir)? {
                let sub = sub?;
                if !sub.file_type()?.is_dir() {
                    continue;
                }
                let sub_path = sub.path();
                let mut removed_any = false;
                for entry in fs::read_dir(&sub_path)? {
                    let entry = entry?;
                    if !entry.file_type()?.is_file() {
                        continue;
                    }
                    stats.blocks_total += 1;
                    let hash = entry.file_name().to_string_lossy().to_string();
                    if referenced.contains(&hash) {
                        stats.blocks_kept += 1;
                    } else {
                        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        fs::remove_file(entry.path())?;
                        stats.blocks_deleted += 1;
                        stats.bytes_deleted += size;
                        removed_any = true;
                    }
                }
                if removed_any {
                    sync_dir(&sub_path);
                }
            }
        }

        let tmp_dir = self.tmp_dir();
        if tmp_dir.exists() {
            for entry in fs::read_dir(&tmp_dir)? {
                let entry = entry?;
                if entry.file_type()?.is_file() {
                    fs::remove_file(entry.path())?;
                    stats.temp_files_removed += 1;
                }
            }
        }

        Ok(stats)
    }

    /// Verify every block referenced by every committed snapshot.
    /// Returns a list of problems found (empty means all blocks verified).
    pub fn verify_referenced_blocks(&self) -> Result<Vec<String>> {
        let _lock = self.lock_shared()?;
        let manifests = self.read_all_manifests_locked()?;
        let mut problems = Vec::new();
        for manifest in &manifests {
            for entry in &manifest.entries {
                let (path, blocks, content_hash, size) = match entry {
                    crate::manifest::Entry::File {
                        path,
                        blocks,
                        content_hash,
                        size,
                        ..
                    }
                    | crate::manifest::Entry::DiskImage {
                        path,
                        blocks,
                        content_hash,
                        size,
                        ..
                    } => (path, blocks, content_hash, size),
                    _ => continue,
                };
                let mut hasher = crate::hash::ContentHasher::new();
                let mut total = 0u64;
                for block in blocks {
                    match self.read_block_locked(&block.hash) {
                        Ok(data) => {
                            if data.len() as u64 != block.size {
                                problems.push(format!(
                                    "snapshot {} entry {path}: block {} size mismatch",
                                    manifest.snapshot_id, block.hash
                                ));
                            }
                            hasher.update(&data);
                            total += data.len() as u64;
                        }
                        Err(e) => problems.push(format!(
                            "snapshot {} entry {path}: block {}: {e}",
                            manifest.snapshot_id, block.hash
                        )),
                    }
                }
                if total != *size {
                    problems.push(format!(
                        "snapshot {} entry {path}: total size {total} != {size}",
                        manifest.snapshot_id
                    ));
                } else if hasher.finalize_hex() != *content_hash {
                    problems.push(format!(
                        "snapshot {} entry {path}: content hash mismatch",
                        manifest.snapshot_id
                    ));
                }
            }
        }
        Ok(problems)
    }

    /// Import an existing committed manifest (e.g. from a mirror) preserving
    /// its snapshot ID and timestamp. Verifies all referenced blocks already
    /// exist in this repository. Returns `true` if newly imported, `false` if
    /// an identical snapshot was already present; conflicting content for an
    /// existing snapshot ID is rejected.
    pub fn import_manifest(&self, manifest: &Manifest) -> Result<bool> {
        validate_snapshot_id(&manifest.snapshot_id)?;
        manifest.validate()?;
        let _lock = self.lock_exclusive()?;
        for entry in &manifest.entries {
            if let crate::manifest::Entry::File { blocks, path, .. }
            | crate::manifest::Entry::DiskImage { blocks, path, .. } = entry
            {
                for block in blocks {
                    if !self.block_path(&block.hash).is_file() {
                        return Err(Error::BlockNotFound(format!(
                            "{} (referenced by {path})",
                            block.hash
                        )));
                    }
                }
            }
        }
        let final_path = self
            .snapshots_dir()
            .join(format!("{}.json", manifest.snapshot_id));
        if final_path.exists() {
            let existing = self.read_manifest_locked(&manifest.snapshot_id)?;
            if existing == *manifest {
                return Ok(false);
            }
            return Err(Error::Conflict(format!(
                "snapshot {} already exists with different content",
                manifest.snapshot_id
            )));
        }
        self.sync_referenced_blocks(&manifest.entries)?;
        let bytes = serde_json::to_vec_pretty(manifest)?;
        let tmp_path = self.tmp_dir().join(format!("snap-{}.json", random_hex(8)));
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        if let Err(e) = fs::rename(&tmp_path, &final_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        sync_dir(&self.snapshots_dir());
        Ok(true)
    }

    /// Re-encrypt every stored block under the repository exclusive lock,
    /// switching to `new_key` (or plaintext when `None`). Blocks are rebuilt
    /// in a staging directory and swapped in atomically only after every block
    /// decrypts/decompresses and re-verifies its content hash; on failure the
    /// original blocks directory is left untouched.
    pub fn reencrypt_blocks(
        &self,
        new_key: Option<[u8; ENCRYPTION_KEY_BYTES]>,
    ) -> Result<ReencryptStats> {
        let _lock = self.lock_exclusive()?;
        let blocks_dir = self.blocks_dir();
        let tag = random_hex(6);
        let new_dir = self.root.join(format!("blocks.new-{tag}"));
        let old_dir = self.root.join(format!("blocks.old-{tag}"));
        fs::create_dir_all(&new_dir)?;
        let result = (|| -> Result<ReencryptStats> {
            let mut stats = ReencryptStats {
                blocks_rewritten: 0,
                bytes_written: 0,
            };
            if blocks_dir.exists() {
                for sub in fs::read_dir(&blocks_dir)? {
                    let sub = sub?;
                    if !sub.file_type()?.is_dir() {
                        continue;
                    }
                    let sub_name = sub.file_name();
                    let target_sub = new_dir.join(&sub_name);
                    fs::create_dir_all(&target_sub)?;
                    for entry in fs::read_dir(sub.path())? {
                        let entry = entry?;
                        if !entry.file_type()?.is_file() {
                            continue;
                        }
                        let hash = entry.file_name().to_string_lossy().to_string();
                        crate::hash::validate_hash(&hash)?;
                        let stored = fs::read(entry.path())?;
                        let data = self.decode_stored_block(&hash, &stored)?;
                        let encoded = encode_block_bytes(new_key.as_ref(), &data)?;
                        let target = target_sub.join(&hash);
                        {
                            let mut f = OpenOptions::new()
                                .write(true)
                                .create_new(true)
                                .open(&target)?;
                            f.write_all(&encoded)?;
                            f.sync_all()?;
                        }
                        stats.blocks_rewritten += 1;
                        stats.bytes_written += encoded.len() as u64;
                    }
                    sync_dir(&target_sub);
                }
            }
            Ok(stats)
        })();
        let stats = match result {
            Ok(stats) => stats,
            Err(e) => {
                let _ = fs::remove_dir_all(&new_dir);
                return Err(e);
            }
        };
        let had_old = blocks_dir.exists();
        if had_old {
            fs::rename(&blocks_dir, &old_dir)?;
        }
        if let Err(e) = fs::rename(&new_dir, &blocks_dir) {
            if had_old {
                let _ = fs::rename(&old_dir, &blocks_dir);
            }
            let _ = fs::remove_dir_all(&new_dir);
            return Err(e.into());
        }
        sync_dir(&self.root);
        if had_old {
            let _ = fs::remove_dir_all(&old_dir);
        }
        Ok(stats)
    }

    /// Replicate all committed snapshots and their referenced blocks to
    /// another repository directory (local disk, mounted NFS/SMB/offsite
    /// volume, or a directory synced by an external tool). Blocks are read
    /// and verified from this repository and written through `dest_key`
    /// encryption if provided; manifests preserve their snapshot IDs and
    /// timestamps. Idempotent: already-present snapshots/blocks are skipped.
    pub fn mirror_to(
        &self,
        dest_root: &Path,
        dest_key: Option<[u8; ENCRYPTION_KEY_BYTES]>,
    ) -> Result<MirrorStats> {
        let dest = Repository::open_with_key(dest_root, dest_key)?;
        let manifests = self.list_manifests()?;
        let mut hashes: HashSet<String> = HashSet::new();
        for manifest in &manifests {
            hashes.extend(manifest.block_hashes());
        }
        let mut snapshots_copied = 0u64;
        let mut blocks_copied = 0u64;
        let mut bytes_copied = 0u64;
        for hash in hashes {
            if dest.has_block(&hash) {
                continue;
            }
            let data = self.get_block(&hash)?;
            if dest.put_block(&hash, &data)? {
                blocks_copied += 1;
                bytes_copied += data.len() as u64;
            }
        }
        for manifest in &manifests {
            if dest.import_manifest(manifest)? {
                snapshots_copied += 1;
            }
        }
        Ok(MirrorStats {
            snapshots_total: manifests.len() as u64,
            snapshots_copied,
            blocks_copied,
            bytes_copied,
        })
    }
}

fn encode_block_bytes(key: Option<&[u8; ENCRYPTION_KEY_BYTES]>, data: &[u8]) -> Result<Vec<u8>> {
    let compressed = zstd::stream::encode_all(data, ZSTD_LEVEL)?;
    match key {
        Some(key) => encrypt_block(key, &compressed),
        None => Ok(compressed),
    }
}

fn encrypt_block(key: &[u8; ENCRYPTION_KEY_BYTES], plaintext: &[u8]) -> Result<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key));
    let mut nonce = [0u8; XNONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ciphertext = cipher
        .encrypt(XNonce::from_slice(&nonce), plaintext)
        .map_err(|_| Error::Config("block encryption failed".to_string()))?;
    let mut out = Vec::with_capacity(ENCRYPTED_BLOCK_MAGIC.len() + XNONCE_LEN + ciphertext.len());
    out.extend_from_slice(ENCRYPTED_BLOCK_MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

fn decrypt_block(
    key: &[u8; ENCRYPTION_KEY_BYTES],
    stored: &[u8],
) -> std::result::Result<Vec<u8>, String> {
    let body = &stored[ENCRYPTED_BLOCK_MAGIC.len()..];
    if body.len() < XNONCE_LEN + 16 {
        return Err("encrypted block is truncated".to_string());
    }
    let (nonce, ciphertext) = body.split_at(XNONCE_LEN);
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key));
    cipher
        .decrypt(XNonce::from_slice(nonce), ciphertext)
        .map_err(|_| "decryption failed (wrong key or corrupted block)".to_string())
}

/// Parse an encryption key from a file containing either 64 hex characters
/// (an optional trailing newline is allowed) or exactly 32 raw bytes.
pub fn load_encryption_key(path: &Path) -> Result<[u8; ENCRYPTION_KEY_BYTES]> {
    let raw = fs::read(path).map_err(|e| {
        Error::Config(format!(
            "cannot read encryption key file {}: {e}",
            path.display()
        ))
    })?;
    if raw.len() == ENCRYPTION_KEY_BYTES {
        let mut key = [0u8; ENCRYPTION_KEY_BYTES];
        key.copy_from_slice(&raw);
        return Ok(key);
    }
    let trimmed = std::str::from_utf8(&raw)
        .map_err(|_| {
            Error::Config(format!(
                "encryption key file {} must contain 64 hex characters or 32 raw bytes",
                path.display()
            ))
        })?
        .trim();
    let decoded = hex::decode(trimmed).map_err(|_| {
        Error::Config(format!(
            "encryption key file {} is not valid hex",
            path.display()
        ))
    })?;
    if decoded.len() != ENCRYPTION_KEY_BYTES {
        return Err(Error::Config(format!(
            "encryption key file {} must decode to 32 bytes (got {})",
            path.display(),
            decoded.len()
        )));
    }
    let mut key = [0u8; ENCRYPTION_KEY_BYTES];
    key.copy_from_slice(&decoded);
    Ok(key)
}

/// Generate a fresh random encryption key as 64 lowercase hex characters.
pub fn generate_encryption_key_hex() -> String {
    let mut key = [0u8; ENCRYPTION_KEY_BYTES];
    rand::thread_rng().fill_bytes(&mut key);
    hex::encode(key)
}

/// Write a newly generated encryption key to `path`, refusing to overwrite an
/// existing file. On Unix the file is created with mode 0600.
pub fn write_encryption_key_file(path: &Path) -> Result<()> {
    let hex_key = generate_encryption_key_hex();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            Error::Config(format!(
                "refusing to overwrite existing encryption key file {}",
                path.display()
            ))
        } else {
            Error::Io(e)
        }
    })?;
    file.write_all(hex_key.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

fn validate_snapshot_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(Error::SnapshotNotFound(id.to_string()));
    }
    Ok(())
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn sync_dir(dir: &Path) {
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256_hex;
    use crate::manifest::{BlockRef, Entry, SnapshotStatus, FORMAT_VERSION};
    use crate::retention::RetentionPolicy;
    use std::io::Read;

    fn draft_for(content: &[u8], job: &str) -> ManifestDraft {
        ManifestDraft {
            format_version: FORMAT_VERSION,
            agent_id: "agent".to_string(),
            job: job.to_string(),
            status: SnapshotStatus::Complete,
            entries: vec![Entry::File {
                path: "data/file.txt".to_string(),
                size: content.len() as u64,
                content_hash: sha256_hex(content),
                blocks: vec![BlockRef {
                    hash: sha256_hex(content),
                    size: content.len() as u64,
                }],
                mode: None,
                mtime: None,
            }],
        }
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn tmp_repo() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::open(dir.path().join("repo")).unwrap();
        (dir, repo)
    }

    #[test]
    #[cfg(unix)]
    fn lock_file_is_writable_by_service_and_admin_users() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, repo) = tmp_repo();
        let _lock = repo.lock_exclusive().unwrap();
        let mode = fs::metadata(repo.lock_path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o666, 0o666, "lock file mode was {:o}", mode);
    }

    #[test]
    fn put_get_and_dedup_blocks() {
        let (_dir, repo) = tmp_repo();
        let data = b"hello block";
        let hash = sha256_hex(data);
        assert!(!repo.has_block(&hash));
        assert!(repo.put_block(&hash, data).unwrap());
        assert!(!repo.put_block(&hash, data).unwrap());
        assert_eq!(repo.get_block(&hash).unwrap(), data);
        assert!(repo.has_block(&hash));
    }

    #[test]
    fn rejects_mismatched_block_upload() {
        let (_dir, repo) = tmp_repo();
        let hash = sha256_hex(b"one");
        assert!(matches!(
            repo.put_block(&hash, b"two"),
            Err(Error::HashMismatch { .. })
        ));
        assert!(!repo.has_block(&hash));
    }

    #[test]
    fn detects_corrupt_stored_block() {
        let (_dir, repo) = tmp_repo();
        let data = b"hello block";
        let hash = sha256_hex(data);
        repo.put_block(&hash, data).unwrap();
        let path = repo.block_path(&hash);
        fs::write(&path, b"garbage").unwrap();
        assert!(matches!(
            repo.get_block(&hash),
            Err(Error::CorruptBlock(_)) | Err(Error::HashMismatch { .. })
        ));
    }

    #[test]
    fn commit_requires_blocks() {
        let (_dir, repo) = tmp_repo();
        let draft = draft_for(b"missing", "job");
        assert!(matches!(repo.commit(draft), Err(Error::BlockNotFound(_))));
    }

    #[test]
    fn commit_and_reload_snapshot() {
        let (_dir, repo) = tmp_repo();
        let content = b"committed content";
        repo.put_block(&sha256_hex(content), content).unwrap();
        let manifest = repo.commit(draft_for(content, "job")).unwrap();
        let loaded = repo.get_manifest(&manifest.snapshot_id).unwrap();
        assert_eq!(loaded, manifest);
        assert_eq!(repo.list_manifests().unwrap().len(), 1);
        assert!(repo.verify_referenced_blocks().unwrap().is_empty());
    }

    #[test]
    fn gc_keeps_referenced_blocks_and_deletes_orphans() {
        let (_dir, repo) = tmp_repo();
        let kept = b"kept content";
        let orphan = b"orphan content";
        repo.put_block(&sha256_hex(kept), kept).unwrap();
        repo.put_block(&sha256_hex(orphan), orphan).unwrap();
        repo.commit(draft_for(kept, "job")).unwrap();

        let stats = repo.gc().unwrap();
        assert_eq!(stats.blocks_deleted, 1);
        assert_eq!(stats.blocks_kept, 1);
        assert!(repo.has_block(&sha256_hex(kept)));
        assert!(!repo.has_block(&sha256_hex(orphan)));
        assert!(repo.verify_referenced_blocks().unwrap().is_empty());
    }

    #[test]
    fn shared_blocks_survive_when_one_snapshot_is_deleted() {
        let (_dir, repo) = tmp_repo();
        let shared = b"shared content";
        let shared_hash = sha256_hex(shared);
        repo.put_block(&shared_hash, shared).unwrap();

        let old = repo
            .commit_at(draft_for(shared, "job"), at("2026-01-01T00:00:00Z"))
            .unwrap();
        let new = repo
            .commit_at(draft_for(shared, "job"), at("2026-03-01T00:00:00Z"))
            .unwrap();

        let policy = RetentionPolicy {
            daily_days: 30,
            monthly_months: 0,
            yearly_years: 0,
        };
        let outcome = repo
            .enforce_retention(&policy, at("2026-03-15T00:00:00Z"))
            .unwrap();
        assert_eq!(outcome.deleted_snapshots, vec![old.snapshot_id.clone()]);
        assert!(repo.get_manifest(&new.snapshot_id).is_ok());

        let stats = repo.gc().unwrap();
        assert_eq!(stats.blocks_deleted, 0);
        assert!(repo.has_block(&shared_hash));
        assert_eq!(repo.get_block(&shared_hash).unwrap(), shared);
    }

    #[test]
    fn gc_deletes_blocks_after_only_referencing_snapshot_is_removed() {
        let (_dir, repo) = tmp_repo();
        let content = b"only in old snapshot";
        let hash = sha256_hex(content);
        repo.put_block(&hash, content).unwrap();
        let old = repo
            .commit_at(draft_for(content, "job"), at("2026-01-01T00:00:00Z"))
            .unwrap();
        let policy = RetentionPolicy {
            daily_days: 0,
            monthly_months: 0,
            yearly_years: 0,
        };
        repo.enforce_retention(&policy, at("2026-03-15T00:00:00Z"))
            .unwrap();
        assert!(matches!(
            repo.get_manifest(&old.snapshot_id),
            Err(Error::SnapshotNotFound(_))
        ));
        let stats = repo.gc().unwrap();
        assert_eq!(stats.blocks_deleted, 1);
        assert!(!repo.has_block(&hash));
    }

    #[test]
    fn gc_aborts_on_corrupt_manifest_and_deletes_nothing() {
        let (_dir, repo) = tmp_repo();
        let content = b"live data";
        let hash = sha256_hex(content);
        repo.put_block(&hash, content).unwrap();
        repo.commit(draft_for(content, "job")).unwrap();
        // Corrupt the manifest file.
        let manifest_path = fs::read_dir(repo.snapshots_dir())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::write(&manifest_path, b"{not json").unwrap();

        assert!(repo.gc().is_err());
        assert!(repo.has_block(&hash));
    }

    #[test]
    fn interrupted_commit_leaves_no_snapshot() {
        let (_dir, repo) = tmp_repo();
        // Simulate a crash before rename: an orphan temp manifest and no block.
        fs::write(repo.tmp_dir().join("snap-crashed.json"), b"{}").unwrap();
        let draft = draft_for(b"never uploaded", "job");
        assert!(repo.commit(draft).is_err());
        assert!(repo.list_manifests().unwrap().is_empty());
        let stats = repo.gc().unwrap();
        assert_eq!(stats.temp_files_removed, 1);
    }

    #[test]
    fn snapshot_id_is_unique_even_with_same_timestamp() {
        let (_dir, repo) = tmp_repo();
        let content = b"same time";
        repo.put_block(&sha256_hex(content), content).unwrap();
        let now = at("2026-01-01T12:00:00Z");
        let a = repo.commit_at(draft_for(content, "j1"), now).unwrap();
        let b = repo.commit_at(draft_for(content, "j2"), now).unwrap();
        assert_ne!(a.snapshot_id, b.snapshot_id);
        assert_eq!(repo.list_manifests().unwrap().len(), 2);
    }

    #[test]
    fn concurrent_writes_are_serialized() {
        let (_dir, repo) = tmp_repo();
        let mut handles = Vec::new();
        for i in 0..8 {
            let repo = repo.clone();
            handles.push(std::thread::spawn(move || {
                let data = format!("thread-{i}").into_bytes();
                let hash = sha256_hex(&data);
                repo.put_block(&hash, &data).unwrap();
                hash
            }));
        }
        let hashes: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        for (i, hash) in hashes.iter().enumerate() {
            assert_eq!(
                repo.get_block(hash).unwrap(),
                format!("thread-{i}").into_bytes()
            );
        }
    }

    #[test]
    fn _io_read_import_used() {
        // Keep `Read` import meaningful for future streaming helpers.
        let mut s = &b"x"[..];
        let mut b = [0u8; 1];
        s.read_exact(&mut b).unwrap();
        assert_eq!(b[0], b'x');
    }
    #[test]
    fn encryption_roundtrip_hides_plaintext_and_requires_key() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let key = [7u8; ENCRYPTION_KEY_BYTES];
        let repo = Repository::open_with_key(&root, Some(key)).unwrap();
        assert!(repo.is_encrypted());
        let data = b"very secret encrypted block content";
        let hash = sha256_hex(data);
        assert!(repo.put_block(&hash, data).unwrap());
        let stored = fs::read(repo.block_path(&hash)).unwrap();
        assert!(stored.starts_with(ENCRYPTED_BLOCK_MAGIC));
        assert!(!stored.windows(data.len()).any(|w| w == data));
        assert_eq!(repo.get_block(&hash).unwrap(), data);
        assert!(repo.verify_referenced_blocks().unwrap().is_empty());

        let plain = Repository::open(&root).unwrap();
        assert!(matches!(
            plain.get_block(&hash),
            Err(Error::CorruptBlock(_))
        ));

        let wrong = Repository::open_with_key(&root, Some([9u8; ENCRYPTION_KEY_BYTES])).unwrap();
        assert!(matches!(
            wrong.get_block(&hash),
            Err(Error::CorruptBlock(_))
        ));
    }

    #[test]
    fn keyed_repository_refuses_plaintext_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let data = b"plain";
        let hash = sha256_hex(data);
        {
            let plain = Repository::open(&root).unwrap();
            plain.put_block(&hash, data).unwrap();
        }
        let keyed = Repository::open_with_key(&root, Some([1u8; ENCRYPTION_KEY_BYTES])).unwrap();
        assert!(matches!(
            keyed.get_block(&hash),
            Err(Error::CorruptBlock(_))
        ));
    }

    #[test]
    fn encryption_key_generation_and_loading() {
        let dir = tempfile::tempdir().unwrap();
        let hex_path = dir.path().join("hex.key");
        write_encryption_key_file(&hex_path).unwrap();
        let loaded = load_encryption_key(&hex_path).unwrap();
        let text = fs::read_to_string(&hex_path).unwrap();
        assert_eq!(text.trim().len(), 64);
        assert_eq!(text.trim(), hex::encode(loaded));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&hex_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(matches!(
            write_encryption_key_file(&hex_path),
            Err(Error::Config(_))
        ));
        assert_eq!(fs::read_to_string(&hex_path).unwrap(), text);

        let raw_path = dir.path().join("raw.key");
        let raw = [3u8; ENCRYPTION_KEY_BYTES];
        fs::write(&raw_path, raw).unwrap();
        assert_eq!(load_encryption_key(&raw_path).unwrap(), raw);

        let bad_path = dir.path().join("bad.key");
        fs::write(&bad_path, "not-a-key").unwrap();
        assert!(matches!(
            load_encryption_key(&bad_path),
            Err(Error::Config(_))
        ));
        assert!(matches!(
            load_encryption_key(&dir.path().join("missing.key")),
            Err(Error::Config(_))
        ));
    }

    #[test]
    fn reencrypt_blocks_rotates_keys_and_enables_encryption() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let content = b"rotation payload block";
        let hash = sha256_hex(content);
        {
            let plain = Repository::open(&root).unwrap();
            plain.put_block(&hash, content).unwrap();
            plain.commit(draft_for(content, "job")).unwrap();
        }
        let key1 = [11u8; ENCRYPTION_KEY_BYTES];
        let key2 = [22u8; ENCRYPTION_KEY_BYTES];
        let plain = Repository::open(&root).unwrap();
        let stats = plain.reencrypt_blocks(Some(key1)).unwrap();
        assert_eq!(stats.blocks_rewritten, 1);
        let keyed = Repository::open_with_key(&root, Some(key1)).unwrap();
        assert_eq!(keyed.get_block(&hash).unwrap(), content);
        assert!(keyed.verify_referenced_blocks().unwrap().is_empty());
        assert!(matches!(
            plain.get_block(&hash),
            Err(Error::CorruptBlock(_))
        ));

        let stats2 = keyed.reencrypt_blocks(Some(key2)).unwrap();
        assert_eq!(stats2.blocks_rewritten, 1);
        let rotated = Repository::open_with_key(&root, Some(key2)).unwrap();
        assert_eq!(rotated.get_block(&hash).unwrap(), content);
        assert!(rotated.verify_referenced_blocks().unwrap().is_empty());
        assert!(matches!(
            keyed.get_block(&hash),
            Err(Error::CorruptBlock(_))
        ));
        let stored = fs::read(rotated.block_path(&hash)).unwrap();
        assert!(stored.starts_with(ENCRYPTED_BLOCK_MAGIC));
    }

    #[test]
    fn reencrypt_failure_leaves_original_blocks_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let key = [5u8; ENCRYPTION_KEY_BYTES];
        let repo = Repository::open_with_key(&root, Some(key)).unwrap();
        let good = b"good block";
        let bad = b"corrupt me";
        let good_hash = sha256_hex(good);
        let bad_hash = sha256_hex(bad);
        repo.put_block(&good_hash, good).unwrap();
        repo.put_block(&bad_hash, bad).unwrap();
        let good_raw_before = fs::read(repo.block_path(&good_hash)).unwrap();
        fs::write(repo.block_path(&bad_hash), b"garbage").unwrap();
        let stats = repo.reencrypt_blocks(Some([6u8; ENCRYPTION_KEY_BYTES]));
        assert!(stats.is_err());
        assert_eq!(
            fs::read(repo.block_path(&good_hash)).unwrap(),
            good_raw_before
        );
        assert_eq!(
            Repository::open_with_key(&root, Some(key))
                .unwrap()
                .get_block(&good_hash)
                .unwrap(),
            good
        );
    }

    #[test]
    fn mirror_repository_reencrypts_blocks_and_preserves_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let src_root = dir.path().join("src");
        let dst_root = dir.path().join("dst");
        let key1 = [1u8; ENCRYPTION_KEY_BYTES];
        let key2 = [2u8; ENCRYPTION_KEY_BYTES];
        let content = b"mirrored snapshot content";
        let src = Repository::open_with_key(&src_root, Some(key1)).unwrap();
        src.put_block(&sha256_hex(content), content).unwrap();
        let manifest = src.commit(draft_for(content, "job")).unwrap();
        let stats = src.mirror_to(&dst_root, Some(key2)).unwrap();
        assert_eq!(stats.snapshots_total, 1);
        assert_eq!(stats.snapshots_copied, 1);
        assert_eq!(stats.blocks_copied, 1);
        assert_eq!(stats.bytes_copied, content.len() as u64);

        let dst = Repository::open_with_key(&dst_root, Some(key2)).unwrap();
        assert_eq!(dst.list_manifests().unwrap(), vec![manifest]);
        assert_eq!(dst.get_block(&sha256_hex(content)).unwrap(), content);
        assert!(dst.verify_referenced_blocks().unwrap().is_empty());
        let raw = fs::read(dst.block_path(&sha256_hex(content))).unwrap();
        assert!(raw.starts_with(ENCRYPTED_BLOCK_MAGIC));
        assert!(Repository::open(&dst_root)
            .unwrap()
            .get_block(&sha256_hex(content))
            .is_err());

        let again = src.mirror_to(&dst_root, Some(key2)).unwrap();
        assert_eq!(again.snapshots_copied, 0);
        assert_eq!(again.blocks_copied, 0);
    }

    #[test]
    fn disk_image_entries_are_verified_by_commit_and_verify() {
        let (_dir, repo) = tmp_repo();
        let content = b"disk image content";
        let hash = sha256_hex(content);
        let draft = ManifestDraft {
            format_version: FORMAT_VERSION,
            agent_id: "agent".to_string(),
            job: "disks".to_string(),
            status: SnapshotStatus::Complete,
            entries: vec![Entry::DiskImage {
                path: "disks/sda".to_string(),
                device: "/dev/sda".to_string(),
                size: content.len() as u64,
                content_hash: hash.clone(),
                blocks: vec![BlockRef {
                    hash: hash.clone(),
                    size: content.len() as u64,
                }],
                sector_size: Some(512),
                model: None,
                serial: None,
                partitions: Vec::new(),
            }],
        };
        assert!(matches!(
            repo.commit(draft.clone()),
            Err(Error::BlockNotFound(_))
        ));
        repo.put_block(&hash, content).unwrap();
        let manifest = repo.commit(draft).unwrap();
        assert!(repo.verify_referenced_blocks().unwrap().is_empty());
        fs::write(repo.block_path(&hash), b"corrupt").unwrap();
        let problems = repo.verify_referenced_blocks().unwrap();
        assert!(!problems.is_empty());
        assert!(problems.iter().any(|p| p.contains("disks/sda")));
        assert_eq!(
            manifest.snapshot_id,
            repo.list_manifests().unwrap()[0].snapshot_id
        );
    }
}

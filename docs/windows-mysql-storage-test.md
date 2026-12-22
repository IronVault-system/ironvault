# MySQL structured-data backup and storage test (Windows 11 VM)

This test measured IronVault storage and recovery with a realistic Windows
database workflow: MySQL Community Server 8.4.7 on Windows was populated with
a multi-million-row `shopdb` database, dumped to SQL, and the near-full SQL
dump disk plus the InnoDB data directory disk were captured with the Windows
`ironvault-agent` whole-disk backup. Both snapshots were then restored
through the bootable Live Recovery environment and verified byte-for-byte
against the manifest content hashes and source file hashes.

Unlike the randomized 2 GiB disk test, the payload here is ordinary,
structured application data: text, SQL syntax, repeated row templates,
indexes, and InnoDB pages. It shows how strongly IronVault's block
compression works on realistic database content.

## Setup

- Host: WinApps Windows 11 VM with `ironvault-agent 0.1.0` running elevated
  (High Mandatory Level), talking to a fresh IronVault server/repository on
  port `18447`.
- MySQL Community Server 8.4.7 Windows ZIP (`mysql-8.4.7-winx64.zip`,
  SHA-256 `fd9bdbd4b5a878d31c8e4067078bd60665b1b3c4677fa1f099416d194b458aff`)
  installed to `C:\mysql\mysql-8.4.7-winx64`; Visual C++ redistributable
  installed first. Verified `mysqld.exe --version` reports `Ver 8.4.7 for
  Win64 on x86_64 (MySQL Community Server - GPL)`.
- MySQL was initialized with `--initialize-insecure` and ran on
  `127.0.0.1:3307` with `--skip-log-bin`, `--mysqlx=0`, 1 GiB InnoDB buffer
  pool, and InnoDB as the only table engine.
- Data volume: fixed 4 GiB VHD `C:\mysql-data.vhd`, attached as
  `\\.\PhysicalDrive4` (MBR, one NTFS volume `IVMYSQLDATA`, drive `M:`).
  - Disk size: 4,294,967,296 bytes (4.000 GiB).
  - NTFS volume: 4,292,866,048 bytes.
  - Data directory after a clean MySQL shutdown: 180 files,
    4,140,529,079 bytes (3,948.72 MiB), with 130,510,848 bytes free.
  - `shopdb` InnoDB tablespaces: 3,770,679,296 bytes (3,596 MiB). The
    remaining data-directory files include redo/undo/doublewrite files and a
    53 MiB `shopsample` smoke-test schema left from validation.
- Dump volume: fixed 2 GiB VHD `C:\mysql-dump.vhd`, attached as
  `\\.\PhysicalDrive5` (MBR, one NTFS volume `IVMYSQLDUMP`, drive `N:`).
  - Disk size: 2,147,483,648 bytes (2.000 GiB).
  - NTFS volume: 2,146,365,440 bytes.
  - Free space after copying the SQL dump: 9,609,216 bytes (~9.16 MiB);
    Windows Explorer showed `9.16 MB free of 1.99 GB`.
- Server repository: empty before this test, plaintext at rest (no repository
  encryption configured), Zstandard level 3 block compression, FastCDC
  chunking, default retention. Two snapshots were committed to the same
  repository, one for each disk.

### Database and generated workload

`shopdb` models an ordinary e-commerce/event workload. Values were generated
with deterministic SQL recursive-CTE inserts using realistic names, cities,
countries, product descriptions, notes, timestamps, statuses, and JSON-like
event payloads — structured application rows rather than random binary data.
It is synthetic test content (no production or personal data), but it has the
same repetitive structure as real SQL dumps and InnoDB pages.

| Table | Rows | Sample columns |
| --- | ---: | --- |
| `customers` | 1,000,000 | name, email, phone, city, country, created_at, notes |
| `products` | 200,000 | SKU, name, category, price, stock, description |
| `orders` | 3,000,000 | customer_id, order_date, status, total, shipping city/country, coupon, notes |
| `order_items` | 6,000,000 | order_id, product_id, quantity, unit_price, line_total |
| `events` | 4,700,000 | user_id, event_type, created_at, JSON-like payload |
| **Total** | **14,900,000** | |

`mysqldump` ran with:

```text
mysqldump.exe --protocol=tcp -h 127.0.0.1 -P 3307 -u root \
  --single-transaction --routines --triggers \
  --result-file=C:\shopdb.sql shopdb
```

- Dump elapsed time: 76.15 seconds, exit 0.
- SQL dump file: `shopdb.sql`, 2,120,065,100 bytes (2,021.85 MiB / 1.9745 GiB),
  SHA-256 `b119846efa727357b757efdc135bbcd8f973e5b03575dd783d6b16a2a390a622`.
- The dump was copied to `N:\shopdb.sql`; the Windows SHA-256 matched the
  source dump hash.

## SQL dump volume snapshot (`mysqldump2g`)

```text
ironvault-agent --config agent-mysql2g.toml backup-disk \
  --job mysqldump2g --device "\\.\PhysicalDrive5"
```

- Snapshot: `20261222T143428Z-b8abbcadc29f8f97`, created
  `2026-12-22T14:34:28Z`, status `complete`.
- Entry: `disks/PhysicalDrive5`, size 2,147,483,648 bytes, content hash
  `f79906135ffc28f0c4ba9bc4f24cff0d48e169149adf86be4bd9cda396ace528`.
- Blocks: 5,997 references to 5,980 unique blocks; 17 duplicate references
  avoided 17,825,792 raw bytes (17.0 MiB). Unique raw content:
  2,129,657,856 bytes (2,031.0 MiB). Average block size 358,093 bytes, range
  4,155 to 1,048,576 bytes.
- 0 errors.

### Repository size

| Item | Bytes | Binary size | Share of 2 GiB disk |
| --- | ---: | ---: | ---: |
| Raw disk image | 2,147,483,648 | 2.000 GiB | 100.000% |
| Block objects stored | 287,474,927 | 274.16 MiB | 13.386% |
| Snapshot manifest | 791,881 | 0.76 MiB | 0.037% |
| **Total snapshot storage** | **288,266,808** | **274.91 MiB** | **13.423%** |
| **Net saved** | **1,859,216,840** | **1,773.09 MiB** | **86.577%** |

So the near-full 2 GiB SQL dump disk produced only **288.3 MB (274.91 MiB)**
of repository data — a **7.45:1** whole-disk-to-repository ratio. Unique
content compressed to **13.499%** of raw with Zstandard (`7.41:1`).

### Where the savings came from

- **Compression of ordinary SQL/data:** 5,975 non-tiny blocks totaling
  2,125,459,397 raw bytes stored as 287,473,478 bytes (**13.525%** of raw,
  saving **86.475%**). Repeated column names, SQL keywords, row structure,
  common names/cities/countries, status values, product words, note templates,
  and JSON keys all compress very well within each chunk.
- **Highly repetitive blocks:** five tiny compressed blocks (four ~1 MiB
  blocks and one 4,155-byte block) totaled 4,198,459 raw bytes but stored as
  only 1,449 bytes. Two 1 MiB repetitive blocks compressed to 50 bytes each
  and were referenced 14 and 5 times; those repeated references account for
  all 17 duplicate block references and 17 MiB of deduplication.
- The manifest added only 791,881 bytes for 5,997 block references.

This is the opposite of the randomized 2 GiB test: ordinary structured text
and numeric rows are highly compressible, while random binary payloads were
not.

## InnoDB data volume snapshot (`mysqldata2g`)

MySQL was shut down cleanly with `mysqladmin shutdown`; the data volume was
then captured while idle:

```text
ironvault-agent --config agent-mysql2g.toml backup-disk \
  --job mysqldata2g --device "\\.\PhysicalDrive4"
```

- Snapshot: `20261222T144707Z-5aefbacd1a3bfee6`, created
  `2026-12-22T14:47:07Z`, status `complete`.
- Entry: `disks/PhysicalDrive4`, size 4,294,967,296 bytes, content hash
  `84d8b24ae5c87f262f44f336d78974911c61c053442f0ac8e31c254b41704554`.
- Backup elapsed time in the VM: 510.05 seconds (~8 min 30 s), 0 errors.
- Agent summary: 9,171 new blocks, 266 reused blocks (265 duplicate
  references within the snapshot plus one 50-byte block already present from
  the SQL dump snapshot).
- Blocks: 9,437 references to 9,172 unique blocks; 265 duplicate references
  avoided 277,872,640 raw bytes (265.0 MiB). Unique raw content:
  4,017,094,656 bytes (3,831.0 MiB). Average block size 455,120 bytes, range
  65,586 to 1,048,576 bytes.

| Item | Bytes | Binary size | Share of 4 GiB disk |
| --- | ---: | ---: | ---: |
| Raw disk image | 4,294,967,296 | 4.000 GiB | 100.000% |
| Block objects in snapshot | 706,829,593 | 674.09 MiB | 16.457% |
| Snapshot manifest | 1,246,823 | 1.19 MiB | 0.029% |
| **Total snapshot contents** | **708,076,416** | **675.27 MiB** | **16.486%** |
| **Net saved** | **3,586,890,880** | **3,420.73 MiB** | **83.514%** |

- Unique content compressed to **17.596%** of raw (`5.68:1`); the
  whole-disk snapshot ratio is **6.07:1**.
- Incremental repository growth after the SQL dump snapshot was
  708,076,366 bytes (50 bytes less because one block was already stored).
- **Both disks combined:** 6.000 GiB raw (2 GiB + 4 GiB) stored as
  996,343,174 bytes (950.19 MiB / 0.9279 GiB) — **15.465%** of raw, saving
  5,446,107,770 bytes (5,193.81 MiB / **84.535%**), an overall **6.47:1**
  ratio.
- Breakdown: 58 highly repetitive blocks totaling 58,277,247 raw bytes
  compressed to 32,907 bytes and were referenced 323 times; all 265 duplicate
  references were among these tiny blocks. The other 9,114 unique blocks
  totaled 3,958,817,409 raw bytes and stored as 706,796,686 bytes (**17.854%**
  of raw, saving **82.146%**).

InnoDB tablespaces contain structured rows on database pages plus allocated
free space, page headers, and zero-like unused regions. That makes them less
compressible than SQL text but still very compressible compared with random
data.

## Recovery verification

Both disk snapshots were restored through the bootable Live Recovery ISO in
QEMU/KVM (2 vCPUs, 1.5 GiB RAM, fresh raw target disk `/dev/vda`) using a
read-only recovery token (`scopes = ["read"]`) and the server CA.

### SQL dump disk (2 GiB)

```text
ironvault-recovery history
ironvault-recovery browse 20261222T143428Z-b8abbcadc29f8f97 --path disks/PhysicalDrive5
ironvault-recovery restore-disk 20261222T143428Z-b8abbcadc29f8f97 \
  disks/PhysicalDrive5 --to /dev/vda --plan
ironvault-recovery restore-disk 20261222T143428Z-b8abbcadc29f8f97 \
  disks/PhysicalDrive5 --to /dev/vda --confirm <code>
```

- Restore log window inside the Live VM: 14:47:53 to 14:51:25 UTC
  (~3 min 32 s / 212 s). The tool reported:
  `disk restore complete: 2147483648 bytes written to /dev/vda (5997 verified blocks, whole partition)`.
- Whole-disk SHA-256 of the restored image matched the manifest content hash
  exactly:
  `f79906135ffc28f0c4ba9bc4f24cff0d48e169149adf86be4bd9cda396ace528`.
- The restored NTFS partition was mounted read-only inside the live VM:
  one file `shopdb.sql` (2,120,065,100 bytes) was present, and its SHA-256
  `b119846efa727357b757efdc135bbcd8f973e5b03575dd783d6b16a2a390a622`
  matched the Windows source dump hash. The restored file's MySQL dump
  header/footer were also readable.

### InnoDB data disk (4 GiB)

```text
ironvault-recovery restore-disk 20261222T144707Z-5aefbacd1a3bfee6 \
  disks/PhysicalDrive4 --to /dev/vda --plan
ironvault-recovery restore-disk 20261222T144707Z-5aefbacd1a3bfee6 \
  disks/PhysicalDrive4 --to /dev/vda --confirm <code>
```

- Restore log window inside the Live VM: 15:28:59 to 15:31:29 UTC
  (~2 min 30 s / 150 s). The tool reported:
  `disk restore complete: 4294967296 bytes written to /dev/vda (9437 verified blocks, whole partition)`.
- Whole-disk SHA-256 of the restored image matched the manifest content hash
  exactly:
  `84d8b24ae5c87f262f44f336d78974911c61c053442f0ac8e31c254b41704554`.
  The host target image `target-4g.img` also matched that hash
  (`INNODB_LIVE_RESTORE_HASH_OK`).
- The restored NTFS partition `/dev/vda1` was mounted read-only with
  `ntfs-3g` inside the live VM. Its `mysql-data` directory contained 180
  files totaling 4,140,529,079 bytes (3,948.72 MiB), matching the source
  data directory. All 180 restored file SHA-256 values matched the Windows
  source hash list (`HASH_ALL_MATCH=YES`), including sample hashes for
  `shopdb/events.ibd` (`230f047e7d622111aae3b40c4cc3b73a284240d86da84793249053c93a25d2c7`)
  and `undo_001` (`9580fb3363f3216ae99dfadca4eb00d929a847de648e2c3b61ab3ec09ad83e30`).
- Server-side integrity check: `ironvault-server verify --config server.toml`
  reported `all referenced blocks verified` for both snapshots.

Verification was at whole-disk and file-hash level with the restored files
mounted read-only; neither restored image was booted as Windows or used to
restart MySQL and run queries.

## Comparison with the randomized 2 GiB test

| Test (single snapshot, empty/plaintext repo) | Raw disk | Dataset on disk | Repository storage | Saved |
| --- | ---: | ---: | ---: | ---: |
| 2 GiB randomized mixed files | 2.000 GiB | 2,010 MiB of high-entropy binary/ASCII | 2,059,036,035 bytes (1.918 GiB) | 4.119% |
| 2 GiB MySQL SQL dump volume | 2.000 GiB | 2,021.85 MiB `shopdb.sql` | 288,266,808 bytes (274.91 MiB) | 86.577% |
| 4 GiB MySQL InnoDB data volume | 4.000 GiB | 3,948.72 MiB data directory | 708,076,416 bytes (675.27 MiB) | 83.514% |

These are different content types, so they are not a like-for-like
benchmark; they show that storage savings depend heavily on data
compressibility. Realistic structured database dumps and InnoDB pages shrank
to roughly one-seventh or one-sixth of the disk size, while deliberately
random payloads saved only a few percent. Both snapshots were first-write
snapshots in a plaintext repository; encryption at rest, which is optional,
was not enabled for this test.

## Screenshots (metadata/file names only, no file contents)

| Nearly full dump disk and MySQL data disk | SQL dump file on the 2 GiB disk |
| --- | --- |
| ![Windows Explorer This PC showing IVMYSQLDATA (M:) with 124 MB free of 3.99 GB and IVMYSQLDUMP (N:) with 9.16 MB free of 1.99 GB](images/windows-mysql-disk-usage.png) | ![Windows Explorer list view showing shopdb.sql, 2,070,377 KB, on IVMYSQLDUMP (N:) without file contents](images/windows-mysql-dump-files.png) |
| **MySQL data directory files** | **`shopdb` InnoDB tablespace files** |
| ![Windows Explorer details view of M:\mysql-data showing schema directories, redo and doublewrite files, ibdata1, mysql.ibd and other server metadata files, no contents](images/windows-mysql-data-dir.png) | ![Windows Explorer details view of M:\mysql-data\shopdb showing events.ibd 1,572,864 KB, order_items.ibd 847,872 KB, orders.ibd 835,584 KB, customers.ibd 360,448 KB, products.ibd 65,536 KB, no contents](images/windows-mysql-shopdb-files.png) |

No file contents are shown in any screenshot — only names, dates, types,
sizes, and disk usage.

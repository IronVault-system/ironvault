# 2 GiB randomized-disk backup and storage test (Windows 11 VM)

This test measured how much repository space IronVault uses when a nearly full
2 GiB Windows disk is backed up. The disk was deliberately filled with
high-entropy files of mixed types so the result is close to a worst case for
compression.

## Setup

- Host: WinApps Windows 11 VM with `ironvault-agent 0.1.0` running elevated
  (High Mandatory Level), talking to a fresh IronVault server/repository on
  port `18446`.
- Dedicated disk: fixed 2 GiB VHD `C:\ivdisk2g.vhd`, attached as
  `\\.\PhysicalDrive3` (MBR, one NTFS volume `IVOPT2G`, drive `G:`).
  - Disk size: 2,147,483,648 bytes (2.000 GiB).
  - NTFS volume: 2,146,365,440 bytes (1.999 GiB).
  - Free space after copying the dataset: 22,040,576 bytes (~21.0 MiB).
- Server repository: empty, plaintext at rest (no repository encryption
  configured), Zstandard level 3 block compression, FastCDC chunking,
  default retention. Snapshot was committed and immutable, verified through
  the read-only Live Recovery path.
- Dataset: 24 files, 2,107,634,392 bytes (2,010 MiB) total, leaving only a few
  MB spare. Office files are valid ZIP containers with randomized binary
  payloads stored uncompressed; text-like files contain randomized printable
  ASCII with periodic newlines. They are synthetic stress-test files, not
  real Office/SQL/CSV documents.

| Type | Files | Size (MiB) | Bytes |
| --- | ---: | ---: | ---: |
| `.pptx` | 4 | 756 | 792,722,392 |
| `.xlsx` | 4 | 498 | 522,189,688 |
| `.docx` | 4 | 480 | 503,315,336 |
| `.sql` | 4 | 144 | 150,994,944 |
| `.csv` | 2 | 64 | 67,108,864 |
| `.txt` | 4 | 48 | 50,331,648 |
| `.json` | 2 | 20 | 20,971,520 |
| **Total** | **24** | **2,010** | **2,107,634,392** |

The 12 Office files account for 1,734 MiB (mostly incompressible random
binary data); the 12 text-like files account for 276 MiB of random printable
ASCII.

## Backup result

```text
ironvault-agent --config agent-opt2g.toml backup-disk --job opt2g --device "\\.\PhysicalDrive3"

disk job 'opt2g': snapshot 20261222T134023Z-acd8a9943337569e committed
(1 disk image(s), 2147483648 bytes, 6635 new blocks, 28 reused blocks, 0 errors)
```

- Snapshot: `20261222T134023Z-acd8a9943337569e`, created
  `2026-12-22T13:40:23Z`, status `complete`.
- Entry: `disks/PhysicalDrive3`, size 2,147,483,648 bytes, content hash
  `8ea26e2bcd9e41a0c342d7349fa4b03ccac44a9787f5c52722224aef01c57bf1`.
- Backup elapsed time in the VM: 240.77 seconds (~4 min 1 s), 0 errors.
- Blocks: 6,663 references to 6,635 unique blocks (28 duplicate references);
  average block 322,299 bytes (~307 KiB), min 57,715 bytes, max 1,048,576
  bytes.

### Repository size

| Item | Bytes | Binary size | Share of 2 GiB disk |
| --- | ---: | ---: | ---: |
| Raw disk image | 2,147,483,648 | 2.000 GiB | 100.000% |
| Block objects stored | 2,058,156,406 | 1.9628 GiB | 95.841% |
| Snapshot manifest | 879,629 | 0.84 MiB | 0.041% |
| **Total repository** | **2,059,036,035** | **1.9176 GiB** | **95.881%** |
| **Net saved** | **88,447,613** | **84.35 MiB** | **4.119%** |

So the almost-full 2 GiB disk produced about **2.059 GB (1.918 GiB) of new
repository data**, a **1.043:1** disk-to-repository ratio. Compression plus
deduplication saved about **88.4 MB (4.1%)**.

### Where the savings came from

- **Deduplication:** 28 duplicate references pointed at two existing 1 MiB
  blocks (one referenced 25 times, one 5 times), avoiding 29,360,128 raw bytes
  (28 MiB, 1.367% of the disk). Both blocks compressed to 50 bytes each.
- **Tiny compressed blocks:** 4 unique blocks totaling 3,203,443 raw bytes
  compressed to 878 bytes total.
- **All other blocks:** 6,631 blocks totaling 2,114,920,077 raw bytes stored as
  2,058,155,528 bytes — **97.316%** of raw, saving **2.684%**.
- **All unique blocks combined:** 2,118,123,520 raw bytes (2,020 MiB) stored
  as 2,058,156,406 bytes — **97.169%** of raw, saving **57.19 MiB (2.831%)**.
- The manifest added only 879,629 bytes for 6,663 block references.

### Why the compression ratio is modest

The dataset was intentionally built to be hard to compress: 1,734 MiB is
random binary inside Office ZIP containers, and the remaining 276 MiB is
random printable ASCII (about 95 symbols, roughly 6.57 bits per byte before
newlines). Zstandard compressed the ASCII portion somewhat and collapsed
repeated/zero-like 1 MiB blocks, but random bytes are essentially
incompressible. A 4.1% reduction is therefore the expected result for this
synthetic stress test, not a measurement of real-world documents with
repetitive content. A second snapshot of an unchanged disk was not measured
here; this figure is for the first snapshot in an empty repository.

## Recovery verification

The snapshot was restored through the bootable Live Recovery ISO in QEMU/KVM
(2 vCPUs, 1.5 GiB RAM, 2 GiB target raw disk `/dev/vda`) using the read-only
recovery token:

```text
ironvault-recovery history
ironvault-recovery browse 20261222T134023Z-acd8a9943337569e --path disks/PhysicalDrive3
ironvault-recovery restore-disk 20261222T134023Z-acd8a9943337569e \
  disks/PhysicalDrive3 --to /dev/vda --plan
ironvault-recovery restore-disk 20261222T134023Z-acd8a9943337569e \
  disks/PhysicalDrive3 --to /dev/vda --confirm <code>
```

- Restore log window inside the Live VM: 13:42:57 to 13:47:21 UTC (~4 min 24 s,
  including sync and partition re-read).
- Whole-disk SHA-256 of the restored image matched the manifest content hash
  exactly:
  `8ea26e2bcd9e41a0c342d7349fa4b03ccac44a9787f5c52722224aef01c57bf1`.
- The restored NTFS partition was mounted read-only inside the live VM:
  24 files were present and **all 24 file SHA-256 hashes matched** the
  host-side staging manifest (no missing, extra, or mismatched files).
- Server-side integrity check: `ironvault-server verify --config server.toml`
  reported `all referenced blocks verified`.

## Screenshots (file names/metadata only, no file contents)

| Nearly full disk | All 24 files |
| --- | --- |
| ![Windows Explorer This PC showing IVOPT2G (G:) with 21.0 MB free of 1.99 GB](images/windows-2gb-disk-usage.png) | ![Windows Explorer list view showing all 24 files on G: without contents](images/windows-2gb-disk-files.png) |
| ![Windows Explorer details view showing file types and sizes](images/windows-2gb-disk-details.png) | ![Windows Explorer details view scrolled to the bottom showing remaining sizes](images/windows-2gb-disk-details-bottom.png) |

No file contents are shown in any screenshot — only names, dates, types,
sizes, and disk usage.

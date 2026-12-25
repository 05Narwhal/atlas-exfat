# atlas-exfat

[![crates.io](https://img.shields.io/crates/v/atlas-exfat.svg)](https://crates.io/crates/atlas-exfat) [![docs](https://img.shields.io/badge/docs-disk--atlas.julianloy.com-blue)](https://disk-atlas.julianloy.com/docs) [![CI](https://github.com/05Narwhal/atlas-exfat/actions/workflows/ci.yml/badge.svg)](https://github.com/05Narwhal/atlas-exfat/actions/workflows/ci.yml) ![License](https://img.shields.io/crates/l/atlas-exfat.svg)

**An exFAT reader and writer.**

exFAT is the default on SDXC cards, large USB drives and many cameras. `atlas-exfat` mounts such a volume from any `BlockSource` and implements `atlas_fs_core::fs::FileSystem`, so it is used exactly like the other `atlas-*` readers.

## Features

- Boot sector, allocation bitmap and FAT; contiguous files and FAT-chained files.
- Directory **entry sets** (file, stream extension, name) with long UTF-16 names, timestamps with UTC offsets, and the volume label.
- A file's data length is honoured, with zeros after its valid data length.
- Entry sets that straddle a cluster boundary are found again by `metadata`.
- **Writing** (`write::mount_writable`): create files and folders, overwrite, rename, move, remove, attributes and times.
- **A consistency check** (`write::check`) that reports and never writes.
- **Volume identity and state**: `identity()` (a key for a saved search index), `volume_uuid()` (the serial, shown as `1234-ABCD`), `health()` (whether a write mount would accept the volume as it stands, from the boot sector's flags) and `capabilities()`.

## Quick start

```rust,no_run
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem};
use atlas_fs_core::io::file::FileSource;

let source = Arc::new(FileSource::open(Path::new("volume.img"))?);
let volume = atlas_exfat::mount(source)?;
println!("{}", volume.info().name);

let mut stream = volume.read_dir(volume.root())?;
let mut batch = DirBatch::new();
while stream.next_batch(&mut batch, 256)? == DirProgress::More {}
for entry in batch.iter() {
    println!("{}", entry.name);
}
```

## How it works

`mount` parses the boot sector (`boot`), loads the first FAT (`table`) and answers `FileSystem` calls. Directories are walked by `dir::Walker` over a cluster chain. A file is the chain of its clusters, or one contiguous run when its stream says it has no FAT chain.

Node ids are the volume byte offset of the file entry set's primary; the root is the first byte of the root cluster plus one. The reader remembers where the stream slot of a set that crosses a cluster boundary lives, in a table capped at `MAX_REMEMBERED` sets, and directories are capped at `MAX_DIR_BYTES` (256 MiB), so a hostile volume cannot make a listing grow without bound.

Builds on `atlas-fat` for the cluster-chain walker.

## Writing

`write::mount_writable` takes a `BlockTarget` and creates files and folders, overwrites, renames and moves, removes, and sets times and attributes; `write::check` reports what is wrong without writing. exFAT has no journal, so writes are ordered so that a cut leaves only what a checker repairs without losing a file. `VolumeDirty` is set while mounted and cleared by `close`, with `PercentInUse`.

It refuses, writing nothing: a volume not removed cleanly or with a medium failure noted, TexFAT, a damaged up-case table, a medium shorter than the volume, and a volume the check finds damaged (the whole volume is checked at the mount). An operation is refused when it cannot be made safely: changing or growing an entry set that straddles a sector in a way one write cannot make, a folder over 256 MiB, a name Windows refuses.

With a repair journal (`WriteOptions::with_repair`), the first change also frees lost clusters, zeroes the FAT links of clusters nothing owns and marks used the clusters that files own but the bitmap has free, after the journal has kept the old bytes. Without a journal nothing is repaired, and a volume with the last fault is refused. Clusters marked bad or kept by BitLocker are never freed, nothing is freed when the walk may have missed something, and the journal does not keep a freed cluster's data. exFAT keeps no free count but `PercentInUse`, which `close` writes.

## Safety and robustness

- **No `unsafe`.** The crate is `#![forbid(unsafe_code)]`.
- **On-disk bytes are hostile.** Every length, offset and count read from a disk is validated before use. Damage is returned as an error, never a panic, an unchecked index or an unbounded loop.
- **Lints enforce it.** Clippy's `indexing_slicing`, `arithmetic_side_effects`, `unwrap_used`, `expect_used` and `panic` lints are on for the library code.
- **Writes only when asked.** `mount` never writes; only `write::mount_writable` does.
- **Fuzzed.** `cargo-fuzz` targets in `fuzz/` run the reader and the writer on arbitrary bytes.

## Feature flags

- `test-util`: exposes the synthetic test image builders and fuzz seed inputs this crate's own tests use, for tests of crates built on it. It is not part of the stable API.

## Install

```toml
[dependencies]
atlas-exfat = "26.2.0-a"
```

Versions follow `26.MAJOR.MINOR-STAGE`: the year, the major and minor version, and a stage letter (`a` alpha, `b` beta, `s` stable). Cargo treats a stage suffix as a pre-release, so name the version exactly as above.

Minimum supported Rust version: 1.88 (edition 2024).

## Documentation

Guides and reference live at [disk-atlas.julianloy.com/docs](https://disk-atlas.julianloy.com/docs).

## Licence

MPL-2.0 (see [LICENSE](LICENSE)). Releases before 26.1.1-a were published under MIT OR Apache-2.0 and stay under it.

<!-- atlas-family -->
## The atlas family

`atlas-exfat` is one of the `atlas-*` crates: read-only, safe-Rust readers for disk formats, built for [Disk Atlas](https://github.com/05Narwhal/DiskAtlas), a fast cross-platform file explorer that reads disks the host OS cannot. They share the traits in [`atlas-fs-core`](https://github.com/05Narwhal/atlas-fs-core).

| Crate | What it reads |
|---|---|
| [`atlas-fs-core`](https://github.com/05Narwhal/atlas-fs-core) | Core traits and types for reading filesystems and disk images: BlockSource, FileSystem, DirStream and one error type |
| [`atlas-partition`](https://github.com/05Narwhal/atlas-partition) | Read GPT, MBR and Apple Partition Map partition tables, with damage reported instead of hidden |
| [`atlas-fat`](https://github.com/05Narwhal/atlas-fat) | Read and write FAT12, FAT16 and FAT32 volumes: boot sector, cluster chains, 8.3 and long names |
| [`atlas-exfat`](https://github.com/05Narwhal/atlas-exfat) | Read and write exFAT volumes: boot sector, allocation bitmap, entry sets, contiguous and chained files |
| [`atlas-ntfs`](https://github.com/05Narwhal/atlas-ntfs) | Read and write NTFS volumes: MFT records, attribute lists, $I30 indexes, LZNT1 compression, alternate data streams and reparse points |
| [`atlas-hfsplus`](https://github.com/05Narwhal/atlas-hfsplus) | Read and write HFS+ and HFSX volumes: catalog and extents B-trees, hard links, decmpfs compression, extended attributes and journal replay |
| [`atlas-hfs`](https://github.com/05Narwhal/atlas-hfs) | Read and write classic HFS (Mac OS Standard) volumes: master directory block, catalog and extents B-trees, forks, Mac text encodings |
| [`atlas-apfs`](https://github.com/05Narwhal/atlas-apfs) | Read APFS containers: checkpoints, object maps, volumes, snapshots, sealed volumes, extended attributes and decmpfs compression |
| [`atlas-btrfs`](https://github.com/05Narwhal/atlas-btrfs) | Read Btrfs volumes: chunk map, subvolumes, inline, regular and sparse extents, zlib, LZO and zstd compression, crc32c checksums |
| [`atlas-xfs`](https://github.com/05Narwhal/atlas-xfs) | Read XFS volumes, versions 4 and 5: shortform, block, leaf and node directories, extent and B-tree data forks |
| [`atlas-iso9660`](https://github.com/05Narwhal/atlas-iso9660) | Read ISO 9660 (ECMA-119) discs with Joliet and Rock Ridge extensions |
| [`atlas-udf`](https://github.com/05Narwhal/atlas-udf) | Read UDF (ECMA-167, OSTA UDF 1.02 to 2.60) discs and images: metadata partitions, extended entries, sparse files |
| [`atlas-dmg`](https://github.com/05Narwhal/atlas-dmg) | Read Apple disk images (UDIF .dmg): zlib, bzip2, LZFSE, LZMA and ADC chunks, plus a bounded property list parser |
| [`atlas-sparsebundle`](https://github.com/05Narwhal/atlas-sparsebundle) | Read Apple sparse bundle and sparse image disk images |
| [`atlas-dc42`](https://github.com/05Narwhal/atlas-dc42) | Read DiskCopy 4.2 floppy disk images |
| [`atlas-vhd`](https://github.com/05Narwhal/atlas-vhd) | Read Microsoft VHD and VHDX virtual disks: fixed, dynamic and differencing images |
| [`atlas-vmdk`](https://github.com/05Narwhal/atlas-vmdk) | Read VMware VMDK virtual disks: monolithic sparse, stream-optimized and descriptor-based images |
| [`atlas-vdi`](https://github.com/05Narwhal/atlas-vdi) | Read VirtualBox VDI virtual disks: dynamic and fixed images |
| [`atlas-luks`](https://github.com/05Narwhal/atlas-luks) | Read LUKS1 and LUKS2 encrypted volumes: keyslot unlock with PBKDF2 or Argon2, AES-XTS and AES-CBC sector decryption |
| [`atlas-bitlocker`](https://github.com/05Narwhal/atlas-bitlocker) | Read BitLocker encrypted volumes: FVE metadata, password and recovery-password unlock, AES-XTS and AES-CBC sector decryption |

Made by Julian A. Loy · [julianloy.com](https://julianloy.com) · [Documentation](https://disk-atlas.julianloy.com/docs)
## Capabilities

<!-- capabilities:exfat -->
**exFAT** (filesystem)

| Feature | Read | Write |
|---|---|---|
| Browse | real images (`release:exFAT`) | - |
| Read data | real images (`release:exFAT`) | - |
| Journal | n/a: TexFAT is not used | n/a |
| ACLs | n/a | n/a |
| Hard links | n/a | n/a |
| Symbolic links | n/a | n/a |
| Compression | n/a | n/a |
| Create | - | real images (`release:exFAT`): fsck.exfat and Windows chkdsk; the mount for writing refuses, writing nothing: a volume left dirty or with a medium failure noted, TexFAT, a damaged up-case table, a medium shorter than the volume, and a volume its check finds damaged; also refused: a name Windows refuses, a folder over 256 MiB |
| Rename and move | - | real images (`release:exFAT`): refused when one write cannot make it: an entry set or a folder's own set that straddles a sector (copy to a new name instead) |
| Remove | - | real images (`release:exFAT`) |
| Overwrite | - | real images (`release:exFAT`) |
| Check | - | real images (`release:exFAT`): reports, never writes |
| Crash safety | - | real images (`release:exFAT`): a lost cluster is put right by chkdsk /f |
| Verify after write | - | implemented (`test:a_copy_that_reads_back_wrong_stops_and_names_the_file`): every file copied in is read back after the commit and compared with the source (done by Disk Atlas, not by this crate); a difference stops the job and names the file; on by default except NTFS on Windows |
| Repair inside a write | - | generated images (`test:lost_clusters_are_freed_at_the_first_write_with_the_old_bytes_kept`): lost clusters, stale FAT entries and clusters that files own marked free, only with a repair journal that keeps the old bytes first (without one the last refuses the volume); not on a volume left dirty (refused); mkfs.exfat images: fsck.exfat -n flags a file's free cluster before the repair and is clean after (fsck.exfat -p fixes that one the same way, by setting the bit); it does not look for lost clusters, so there it confirms the result and not the fault; no chkdsk run on a repaired volume |

Limits and unsupported features:

- The search-index marker (`identity`, on a read mount; a write mount has none) is a best effort: it covers the allocation bitmap (its two ends when it is over 1 MiB) and the root folder's first 64 KiB, so a file rewritten in place in a subfolder, with the same number of clusters, is not noticed.
- The health verdict reads the boot sector (dirty, medium failure, TexFAT, active FAT, a short medium); damage inside the tree, a wrong up-case checksum and bitmap faults are found by the check, which `write::write_check_with` and the write mount both run.

Names: up to 255 UTF-16 units, UTF-16, folded by the volume's up-case table; refused: control characters and the characters Windows refuses.
<!-- /capabilities:exfat -->

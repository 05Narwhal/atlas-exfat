# Changelog

## Unreleased

- `write::mount_writable` checks the whole volume first and refuses a damaged one (a chain that runs into a free cluster, two files in one cluster, a wrong set checksum), as it already refused a dirty one.
- Repair inside a write: with `WriteOptions::with_repair` (an `atlas_fs_core::repair::RepairJournal`), the first change frees lost clusters, zeroes the FAT links of clusters nothing owns and marks used what files own but the bitmap has free, after the journal has kept the old bytes. Without a journal nothing is repaired. `WriteOptions` has a new field, `repair`.
- The check follows the up-case table's FAT chain (a table in pieces was taken for one run) and no longer reports a cluster marked bad as lost.

## 26.1.1-a

- Licence: MPL-2.0. The releases up to 26.0.x were published under MIT OR Apache-2.0 and keep that licence; the version moves to 26.1.1-a so the new licence is on crates.io.

## 26.0.2-a

Crate metadata: the documentation link now points to https://disk-atlas.julianloy.com/docs and the homepage field is removed. No code changes.

## 26.0.1-a

- Initial release, extracted from Disk Atlas: exFAT volumes, entry sets, long names, timestamps and the allocation map.

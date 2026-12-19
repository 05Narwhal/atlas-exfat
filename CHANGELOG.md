# Changelog

## Unreleased

- `FileSystem::identity` (search-index key: `id` from the serial, size and cluster size; `change` from the allocation bitmap (its two ends when over 1 MiB) and the root folder's first 64 KiB, best effort; made at mount; a write mount reports none), `volume_uuid` (the serial, `Serial32`), `health` (the write mount's own refusals, from one decision: not removed cleanly, a medium failure, TexFAT, an active second FAT, a medium shorter than the volume) and `capabilities`, on the read and the write mount (Y5 M4). A medium failure now says so, not "not removed cleanly".
- `write::write_check_with(source, options)`, and `write_check` now reads the whole volume as the mount does: a volume the mount refuses as damaged is refused by the preflight, with the same words (with a repair journal in the options, a volume whose only fault is clusters that files own marked free is allowed, as the mount allows it).
- `write::mount_writable` checks the whole volume first and refuses a damaged one (a chain that runs into a free cluster, two files in one cluster, a wrong set checksum), as it already refused a dirty one.
- Repair inside a write: with `WriteOptions::with_repair` (an `atlas_fs_core::repair::RepairJournal`), the first change frees lost clusters, zeroes the FAT links of clusters nothing owns and marks used what files own but the bitmap has free, after the journal has kept the old bytes. Without a journal nothing is repaired. `WriteOptions` has a new field, `repair`.
- The check follows the up-case table's FAT chain (a table in pieces was taken for one run) and no longer reports a cluster marked bad as lost.

## 26.1.1-a

- Licence: MPL-2.0. The releases up to 26.0.x were published under MIT OR Apache-2.0 and keep that licence; the version moves to 26.1.1-a so the new licence is on crates.io.

## 26.0.2-a

Crate metadata: the documentation link now points to https://disk-atlas.julianloy.com/docs and the homepage field is removed. No code changes.

## 26.0.1-a

- Initial release, extracted from Disk Atlas: exFAT volumes, entry sets, long names, timestamps and the allocation map.

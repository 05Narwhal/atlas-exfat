// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.
//! What this crate can do, as data. The README table is generated from it;
//! `tests/capabilities.rs` fails when the two drift apart.

use atlas_fs_core::capability::{
    Capabilities, Cell, Feature as F, Kind, Level as L, NameRule, NameUnit,
};

const EXFAT_READ: &[Cell] = &[
    Cell::new(F::Browse, L::RealImages).proof("release:exFAT"),
    Cell::new(F::ReadData, L::RealImages).proof("release:exFAT"),
    Cell::new(F::Journal, L::NotApplicable).note("TexFAT is not used"),
    Cell::new(F::Acls, L::NotApplicable),
    Cell::new(F::HardLinks, L::NotApplicable),
    Cell::new(F::SymLinks, L::NotApplicable),
    Cell::new(F::Compression, L::NotApplicable),
];

const EXFAT_WRITE: &[Cell] = &[
    Cell::new(F::Create, L::RealImages)
        .proof("release:exFAT")
        .note("fsck.exfat and Windows chkdsk; the mount for writing refuses, writing nothing: a volume left dirty or with a medium failure noted, TexFAT, a damaged up-case table, a medium shorter than the volume, and a volume its check finds damaged; also refused: a name Windows refuses, a folder over 256 MiB"),
    Cell::new(F::Rename, L::RealImages)
        .proof("release:exFAT")
        .note("refused when one write cannot make it: an entry set or a folder's own set that straddles a sector (copy to a new name instead)"),
    Cell::new(F::Remove, L::RealImages).proof("release:exFAT"),
    Cell::new(F::Overwrite, L::RealImages).proof("release:exFAT"),
    Cell::new(F::Check, L::RealImages)
        .proof("release:exFAT")
        .note("reports, never writes"),
    Cell::new(F::CrashSafety, L::RealImages)
        .proof("release:exFAT")
        .note("a lost cluster is put right by chkdsk /f"),
    Cell::new(F::VerifyAfterWrite, L::Implemented).proof("test:a_copy_that_reads_back_wrong_stops_and_names_the_file").note("every file copied in is read back after the commit and compared with the source (done by Disk Atlas, not by this crate); a difference stops the job and names the file; on by default except NTFS on Windows"),
    Cell::new(F::RepairInWrite, L::GeneratedImages)
        .proof("test:lost_clusters_are_freed_at_the_first_write_with_the_old_bytes_kept")
        .note("lost clusters, stale FAT entries and clusters that files own marked free, only with a repair journal that keeps the old bytes first (without one the last refuses the volume); not on a volume left dirty (refused); mkfs.exfat images: fsck.exfat -n flags a file's free cluster before the repair and is clean after (fsck.exfat -p fixes that one the same way, by setting the bit); it does not look for lost clusters, so there it confirms the result and not the fault; no chkdsk run on a repaired volume"),
];

/// What this crate reads and writes, per feature, and how each is known.
pub const CAPABILITIES: &[Capabilities] =
    &[
        Capabilities::new("exfat", "exFAT", Kind::Filesystem, EXFAT_READ, EXFAT_WRITE)
            .crate_name("atlas-exfat")
            .limits(&[
                "The search-index marker (`identity`, on a read mount; a write mount has none) is a best effort: it covers the allocation bitmap (its two ends when it is over 1 MiB) and the root folder's first 64 KiB, so a file rewritten in place in a subfolder, with the same number of clusters, is not noticed.",
                "The health verdict reads the boot sector (dirty, medium failure, TexFAT, active FAT, a short medium); damage inside the tree, a wrong up-case checksum and bitmap faults are found by the check, which `write::write_check_with` and the write mount both run.",
            ])
            .name_rule(
                NameRule::new(
                    255,
                    NameUnit::Utf16,
                    "UTF-16, folded by the volume's up-case table",
                )
                .forbidden("control characters and the characters Windows refuses"),
            ),
    ];

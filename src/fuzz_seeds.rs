// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Seed inputs for the exFAT fuzz target in `fuzz/`.

use super::test_volume::{blank, crowded, standard};

/// The standard volume and the crowded one, cut after the last cluster in
/// use, and two blank volumes laid out as `mkfs.exfat` does (the writer's
/// seeds: they have an up-case table and a bitmap the writer accepts).
pub fn volumes() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("exfat-standard", standard().trimmed()),
        ("exfat-crowded", crowded().trimmed()),
        ("exfat-blank-512", blank(512, 300)),
        ("exfat-blank-4k", blank(4096, 120)),
    ]
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use atlas_fs_core::fs::FileSystem;
    use atlas_fs_core::io::block::MemSource;

    use super::volumes;

    /// The largest input the fuzz run accepts (`-max_len=1048576`).
    const MAX_SEED: usize = 1 << 20;

    /// A blank volume with one fault of the allocation: its last cluster marked used and
    /// ended in the FAT while nothing owns it, or (`owned`) the root's cluster marked free.
    fn faulty(mut image: Vec<u8>, owned: bool) -> Vec<u8> {
        let geo = crate::boot::parse(&image).expect("boot sector");
        let heap = usize::try_from(geo.heap_offset).expect("offset");
        let cluster = if owned {
            geo.root_cluster
        } else {
            geo.last_cluster()
        };
        // The bitmap is cluster 2: the heap's first bytes.
        let bit = usize::try_from(cluster - 2).expect("cluster");
        image[heap + bit / 8] ^= 1 << (bit % 8);
        if !owned {
            let at = usize::try_from(geo.fat_offset + u64::from(cluster) * 4).expect("offset");
            image[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        }
        image
    }

    /// Writes the seeds into `$ATLAS_FUZZ_SEEDS/exfat_mount` and `exfat_write`, with an `exfat-`
    /// prefix so other seeds in that folder stay. Run it with
    /// `cargo test --lib write_fuzz_seeds -- --ignored`.
    #[test]
    #[ignore = "writes files; run by the fuzz CI job"]
    fn write_fuzz_seeds() {
        let Some(root) = std::env::var_os("ATLAS_FUZZ_SEEDS") else {
            return;
        };
        let mount_dir = Path::new(&root).join("exfat_mount");
        let write_dir = Path::new(&root).join("exfat_write");
        fs::create_dir_all(&mount_dir).expect("create seed directory");
        fs::create_dir_all(&write_dir).expect("create seed directory");
        for (name, image) in volumes() {
            fs::write(mount_dir.join(name), &image).expect("write mount seed");
            // The writer starts from the same volumes.
            fs::write(write_dir.join(name), &image).expect("write seed");
            // And the blank ones with a fault, so that the repair runs from the start.
            if name.starts_with("exfat-blank") {
                for (suffix, owned) in [("lost", false), ("unmarked", true)] {
                    fs::write(
                        write_dir.join(format!("{name}-{suffix}")),
                        faulty(image.clone(), owned),
                    )
                    .expect("write seed");
                }
            }
        }
    }

    /// Every seed fits the run's input limit, mounts and lists its root, so the
    /// target starts on the valid path.
    #[test]
    fn mount_seeds_are_valid_and_small() {
        for (name, image) in volumes() {
            assert!(image.len() <= MAX_SEED, "{name}: {} bytes", image.len());
            let volume = crate::mount(Arc::new(MemSource::new(image)))
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(volume.read_dir(volume.root()).is_ok(), "{name}");
        }
    }
}

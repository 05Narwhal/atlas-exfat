// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What the volume's own state says about writing it: the one decision
//! [`FileSystem::health`](atlas_fs_core::fs::FileSystem::health) and the write
//! mount share, and the 128-bit mix the volume identity is made with.

use atlas_fs_core::fs::{HealthFlag, VolumeHealth, WriteVerdict};

use crate::boot::{FLAG_MEDIA_FAILURE, FLAG_VOLUME_DIRTY, Geometry};

/// One reason the write mount refuses the volume as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// What the volume's health calls it.
    pub flag: HealthFlag,
    /// The words the person is given.
    pub reason: &'static str,
}

/// Every state of the volume that makes the write mount refuse it, in the order the mount checks
/// them: the first is the one it gives. `medium` is the length of the device or image.
pub(crate) fn refusals(geo: &Geometry, medium: u64) -> Vec<Refusal> {
    let mut out = Vec::new();
    if geo.volume_bytes > medium {
        out.push(Refusal {
            flag: HealthFlag::ErrorsRecorded,
            reason: "the device or image is shorter than the volume says",
        });
    }
    if geo.fats != 1 {
        out.push(Refusal {
            flag: HealthFlag::ReadOnlyFeature,
            reason: "this volume is TexFAT (two FATs), which is not written",
        });
    }
    if geo.volume_flags & 1 != 0 {
        out.push(Refusal {
            flag: HealthFlag::ReadOnlyFeature,
            reason: "the volume keeps its second FAT as the active one",
        });
    }
    if geo.volume_flags & FLAG_VOLUME_DIRTY != 0 {
        out.push(Refusal {
            flag: HealthFlag::Dirty,
            reason: "the volume was not removed cleanly: run Windows' disk check on it first",
        });
    }
    if geo.volume_flags & FLAG_MEDIA_FAILURE != 0 {
        out.push(Refusal {
            flag: HealthFlag::ErrorsRecorded,
            reason: "the volume noted a medium failure: run Windows' disk check on it first",
        });
    }
    out
}

/// The health those refusals make: every flag, and the first as the verdict.
pub(crate) fn health(refusals: &[Refusal]) -> VolumeHealth {
    let mut flags: Vec<HealthFlag> = Vec::new();
    for r in refusals {
        if !flags.contains(&r.flag) {
            flags.push(r.flag);
        }
    }
    match refusals.first() {
        Some(first) => VolumeHealth::new(flags, WriteVerdict::Refused(first.flag)),
        None => VolumeHealth::clean(),
    }
}

/// A 128-bit mix of the bytes it is given: stable across versions of Rust and of this crate, so a
/// saved search index can be compared with it later. Not a cryptographic hash.
pub(crate) struct Mix {
    a: u64,
    b: u64,
}

impl Mix {
    pub(crate) fn new() -> Self {
        Self {
            a: 0xCBF2_9CE4_8422_2325,
            b: 0x9E37_79B9_7F4A_7C15,
        }
    }

    fn word(&mut self, w: u64) {
        self.a = (self.a ^ w)
            .wrapping_mul(0x0000_0100_0000_01B3)
            .rotate_left(29);
        self.b = (self.b.rotate_left(31) ^ w).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ self.a;
    }

    /// Adds `bytes`; how they are cut into calls matters.
    pub(crate) fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for w in words {
            self.word(u64::from_le_bytes(*w));
        }
        let mut last = [0u8; 8];
        for (slot, byte) in last.iter_mut().zip(rest) {
            *slot = *byte;
        }
        self.word(u64::from_le_bytes(last));
        self.word(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    }

    pub(crate) fn finish(self) -> [u8; 16] {
        fn fin(mut x: u64) -> u64 {
            x ^= x >> 30;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x ^= x >> 27;
            x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^ (x >> 31)
        }
        let mut out = [0u8; 16];
        let (low, high) = out.split_at_mut(8);
        low.copy_from_slice(&fin(self.a ^ self.b.rotate_left(17)).to_le_bytes());
        high.copy_from_slice(&fin(self.b ^ self.a.rotate_left(43)).to_le_bytes());
        out
    }
}

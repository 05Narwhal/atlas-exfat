// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Building file entry sets and the times they carry.

use atlas_fs_core::fs::Timestamp;

use crate::dir::{SLOT, TYPE_FILE, TYPE_NAME, TYPE_STREAM};

/// Attribute: read only.
pub const ATTR_READ_ONLY: u16 = 0x01;
/// Attribute: archive.
pub const ATTR_ARCHIVE: u16 = 0x20;
/// Stream flag: allocation possible.
pub const FLAG_ALLOC: u8 = 0x01;
/// Name units in one name entry.
pub const UNITS_PER_NAME: usize = 15;

/// A time as an entry stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    /// Date in the high 16 bits, time in the low 16.
    pub packed: u32,
    /// 10 ms increments on top of the 2-second time (0..=199).
    pub tenths: u8,
    /// UTC offset: bit 7 set, the low 7 bits quarter hours (two's complement).
    pub offset: u8,
}

// Days since 1970-01-01 to a civil date (Howard Hinnant's civil_from_days).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// The stamp for `ts` in the zone `offset_secs` east of UTC (local time with
/// the offset recorded, rounded to a quarter hour).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
pub fn stamp_of(ts: Timestamp, offset_secs: i32) -> Stamp {
    let quarters = (offset_secs / 900).clamp(-64, 63);
    let offset = 0x80 | ((quarters as i8 as u8) & 0x7F);
    let local = ts.unix_seconds().saturating_add(i64::from(quarters) * 900);
    let (days, secs) = (local.div_euclid(86_400), local.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    let (date, time, tenths): (u32, u32, u8) = if y < 1980 {
        ((1 << 5) | 1, 0, 0)
    } else if y > 2107 {
        ((127 << 9) | (12 << 5) | 31, (23 << 11) | (59 << 5) | 29, 0)
    } else {
        let (h, mi, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
        (
            (((y - 1980) as u32) << 9) | (m << 5) | d,
            ((h as u32) << 11) | ((mi as u32) << 5) | (s as u32 / 2),
            (((s % 2) * 100) as u32 + ts.subsec_nanos() / 10_000_000).min(199) as u8,
        )
    };
    Stamp {
        packed: (date << 16) | time,
        tenths,
        offset,
    }
}

/// What a set says, to build its bytes.
#[derive(Debug, Clone, Copy)]
pub struct Fields {
    /// Attribute word.
    pub attr: u16,
    /// Creation time.
    pub created: Stamp,
    /// Modification time.
    pub modified: Stamp,
    /// Last access time.
    pub accessed: Stamp,
    /// Stream flags.
    pub flags: u8,
    /// First cluster (0 when empty).
    pub first: u32,
    /// Bytes of content (a folder's: its clusters).
    pub len: u64,
}

/// The checksum of a set (all its bytes but the checksum field itself).
pub fn set_checksum(set: &[u8]) -> u16 {
    let mut sum = 0u16;
    for (i, &b) in set.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        sum = (if sum & 1 != 0 { 0x8000u16 } else { 0 })
            .wrapping_add(sum >> 1)
            .wrapping_add(u16::from(b));
    }
    sum
}

/// Slots a set for a name of `units` UTF-16 units takes.
pub fn slots_for(units: usize) -> usize {
    units.div_ceil(UNITS_PER_NAME).saturating_add(2)
}

/// The bytes of a whole set, checksum filled in.
pub fn build_set(name: &[u16], hash: u16, f: &Fields) -> Vec<u8> {
    let n = slots_for(name.len());
    let mut set = vec![0u8; n.saturating_mul(SLOT)];
    let put = |set: &mut [u8], at: usize, bytes: &[u8]| {
        if let Some(dst) = set.get_mut(at..at.saturating_add(bytes.len())) {
            dst.copy_from_slice(bytes);
        }
    };
    put(
        &mut set,
        0,
        &[TYPE_FILE, u8::try_from(n.saturating_sub(1)).unwrap_or(0)],
    );
    put(&mut set, 4, &f.attr.to_le_bytes());
    put(&mut set, 8, &f.created.packed.to_le_bytes());
    put(&mut set, 12, &f.modified.packed.to_le_bytes());
    put(&mut set, 16, &f.accessed.packed.to_le_bytes());
    put(&mut set, 20, &[f.created.tenths, f.modified.tenths]);
    put(
        &mut set,
        22,
        &[f.created.offset, f.modified.offset, f.accessed.offset],
    );
    let s = SLOT;
    put(
        &mut set,
        s,
        &[
            TYPE_STREAM,
            f.flags,
            0,
            u8::try_from(name.len()).unwrap_or(0),
        ],
    );
    put(&mut set, s.saturating_add(4), &hash.to_le_bytes());
    put(&mut set, s.saturating_add(8), &f.len.to_le_bytes());
    put(&mut set, s.saturating_add(20), &f.first.to_le_bytes());
    put(&mut set, s.saturating_add(24), &f.len.to_le_bytes());
    for (i, chunk) in name.chunks(UNITS_PER_NAME).enumerate() {
        let base = i.saturating_add(2).saturating_mul(SLOT);
        put(&mut set, base, &[TYPE_NAME, 0]);
        for (k, u) in chunk.iter().enumerate() {
            put(
                &mut set,
                base.saturating_add(2).saturating_add(k.saturating_mul(2)),
                &u.to_le_bytes(),
            );
        }
    }
    let sum = set_checksum(&set);
    put(&mut set, 2, &sum.to_le_bytes());
    set
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_has_the_right_shape_and_checksum() {
        let name: Vec<u16> = "a name needing two name slots".encode_utf16().collect();
        let stamp = stamp_of(Timestamp::from_unix_nanos(1_700_000_000_123_000_000), 3600);
        let f = Fields {
            attr: ATTR_ARCHIVE,
            created: stamp,
            modified: stamp,
            accessed: stamp,
            flags: 0x03,
            first: 9,
            len: 1234,
        };
        let set = build_set(&name, 0x1234, &f);
        assert_eq!(set.len(), 4 * SLOT);
        assert_eq!(set[0], 0x85);
        assert_eq!(set[1], 3);
        assert_eq!(set[SLOT], 0xC0);
        assert_eq!(set[SLOT + 3], u8::try_from(name.len()).unwrap());
        assert_eq!(set[2 * SLOT], 0xC1);
        let stored = u16::from_le_bytes([set[2], set[3]]);
        assert_eq!(stored, set_checksum(&set));
        let meta = crate::dir::Meta::parse(&set[..SLOT], &set[SLOT..2 * SLOT]).unwrap();
        assert_eq!(meta.first_cluster, 9);
        assert_eq!(meta.data_len, 1234);
        assert!(meta.contiguous());
        // The time reads back to the same instant, to a 10 ms step.
        let back = meta.modified_time().unwrap().unix_nanos();
        assert_eq!(back / 10_000_000, 1_700_000_000_123_000_000 / 10_000_000);
    }

    #[test]
    fn times_clamp_to_the_representable_years() {
        let low = stamp_of(Timestamp::from_unix_nanos(0), 0);
        assert_eq!(low.packed >> 16, (1 << 5) | 1);
        let high = stamp_of(Timestamp::from_unix_nanos(i64::MAX / 2), 0);
        assert_eq!(high.packed >> 25, 127);
        assert_eq!(
            stamp_of(
                Timestamp::from_unix_nanos(86_400_000_000_000 * 20_000),
                -3600 * 5
            )
            .offset
                & 0x80,
            0x80
        );
    }
}

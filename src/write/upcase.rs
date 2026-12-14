// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The volume's up-case table: how names are folded for comparing and for the
//! name hash of a file's stream entry.

/// Units a table can map (every UTF-16 code unit).
const UNITS: usize = 1 << 16;
/// Most bytes of table the volume may declare (the table is 128 KiB at most
/// when written out in full).
pub const MAX_TABLE_BYTES: u64 = 2 * UNITS as u64;

/// A decoded up-case table.
pub struct Upcase {
    map: Vec<u16>,
}

impl Upcase {
    /// Decodes a table: little-endian units, where `0xFFFF` followed by a
    /// count skips that many units that map to themselves. `None` when the
    /// table maps more than 65 536 units.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let mut map: Vec<u16> = (0..=u16::MAX).collect();
        let mut units = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c));
        let mut at = 0usize;
        while let Some(u) = units.next() {
            if u == 0xFFFF
                && let Some(skip) = units.next()
            {
                at = at.checked_add(usize::from(skip))?;
            } else {
                // A literal. (A lone 0xFFFF at the very end is the last code
                // unit mapping to itself, as `mkfs.exfat` writes it.)
                if let Some(slot) = map.get_mut(at) {
                    *slot = u;
                }
                at = at.checked_add(1)?;
            }
            if at > UNITS {
                return None;
            }
        }
        Some(Self { map })
    }

    /// The folded form of one unit.
    pub fn fold(&self, unit: u16) -> u16 {
        self.map.get(usize::from(unit)).copied().unwrap_or(unit)
    }

    /// A name folded, as the key names are compared by.
    pub fn key(&self, name: &[u16]) -> Vec<u16> {
        name.iter().map(|&u| self.fold(u)).collect()
    }

    /// The 16-bit hash of the folded name that a stream entry stores.
    pub fn hash(&self, name: &[u16]) -> u16 {
        let mut hash = 0u16;
        for &u in name {
            for b in self.fold(u).to_le_bytes() {
                hash = (if hash & 1 != 0 { 0x8000u16 } else { 0 })
                    .wrapping_add(hash >> 1)
                    .wrapping_add(u16::from(b));
            }
        }
        hash
    }
}

/// The checksum of an up-case table's bytes (as the table's entry stores it).
pub fn table_checksum(bytes: &[u8]) -> u32 {
    let mut sum = 0u32;
    for &b in bytes {
        sum = (if sum & 1 != 0 { 0x8000_0000u32 } else { 0 })
            .wrapping_add(sum >> 1)
            .wrapping_add(u32::from(b));
    }
    sum
}

#[cfg(any(test, feature = "test-util"))]
/// A small table for test volumes: ASCII and Latin-1 letters, `ÿ` to `Ÿ`.
pub fn small_table() -> Vec<u8> {
    let mut units: Vec<u16> = (0..0x100u16).collect();
    for u in units.iter_mut() {
        let v = *u;
        if (0x61..=0x7A).contains(&v) || ((0xE0..=0xFE).contains(&v) && v != 0xF7) {
            *u = v.wrapping_sub(0x20);
        } else if v == 0xFF {
            *u = 0x178;
        }
    }
    units.push(0xFFFF);
    units.push(u16::try_from(UNITS.saturating_sub(0x100)).unwrap_or(0));
    units.iter().flat_map(|u| u.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_small_table_folds_and_skips() {
        let t = Upcase::parse(&small_table()).unwrap();
        assert_eq!(t.fold(u16::from(b'a')), u16::from(b'A'));
        assert_eq!(t.fold(0xE9), 0xC9);
        assert_eq!(t.fold(0xF7), 0xF7);
        assert_eq!(t.fold(0xFF), 0x178);
        assert_eq!(t.fold(0x3B1), 0x3B1);
        assert_eq!(t.fold(0xFFFF), 0xFFFF);
    }

    #[test]
    fn a_table_that_maps_too_much_is_refused() {
        let mut bytes = Vec::new();
        for _ in 0..3 {
            bytes.extend_from_slice(&0xFFFFu16.to_le_bytes());
            bytes.extend_from_slice(&0xFFFFu16.to_le_bytes());
        }
        assert!(Upcase::parse(&bytes).is_none());
        // A lone marker with no count is the last unit mapping to itself.
        assert!(Upcase::parse(&0xFFFFu16.to_le_bytes()).is_some());
    }

    #[test]
    fn the_hash_follows_the_specification() {
        let t = Upcase::parse(&small_table()).unwrap();
        let name: Vec<u16> = "hello.txt".encode_utf16().collect();
        let upper: Vec<u16> = "HELLO.TXT".encode_utf16().collect();
        assert_eq!(t.hash(&name), t.hash(&upper));
        assert_ne!(t.hash(&name), t.hash(&upper[..4]));
    }
}

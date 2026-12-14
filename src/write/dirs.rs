// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A folder held in memory for the writer: its bytes, where they lie on the
//! volume, and an index of its names.

use std::collections::HashMap;
use std::ops::Range;

use super::entries::UNITS_PER_NAME;
use super::upcase::Upcase;
use crate::dir::{SLOT, TYPE_FILE, TYPE_NAME, TYPE_STREAM};

/// Most bytes of folder the writer holds (the reader's limit).
pub const MAX_BYTES: u64 = crate::MAX_DIR_BYTES;

/// One live name in a folder.
#[derive(Debug, Clone, Copy)]
pub struct Item {
    /// The first slot of its set.
    pub first: usize,
    /// Slots in the set.
    pub count: usize,
}

/// A folder: `bytes` is the whole of it, `runs` says where on the volume.
pub struct Dir {
    /// The clusters of its chain, in order.
    pub clusters: Vec<u32>,
    /// Its bytes.
    pub bytes: Vec<u8>,
    /// `(volume offset, length)` pieces of the bytes, in order, merged where
    /// they touch.
    pub runs: Vec<(u64, u64)>,
    /// True when its set says it has no FAT chain (never the root).
    pub contiguous: bool,
    /// Folded names to their sets.
    pub items: HashMap<Vec<u16>, Item>,
    /// The first slot of a set to its folded name.
    pub by_first: HashMap<usize, Vec<u16>>,
    /// The first slot of the unused tail (a zero type byte).
    pub end: usize,
    /// Some slot below `end` is free (a deleted set).
    pub holes: bool,
}

fn type_at(bytes: &[u8], slot: usize) -> u8 {
    bytes.get(slot.saturating_mul(SLOT)).copied().unwrap_or(0)
}

impl Dir {
    /// A folder from its bytes and layout, indexed.
    pub fn new(
        clusters: Vec<u32>,
        bytes: Vec<u8>,
        runs: Vec<(u64, u64)>,
        contiguous: bool,
        upcase: &Upcase,
    ) -> Self {
        let mut dir = Self {
            clusters,
            bytes,
            runs,
            contiguous,
            items: HashMap::new(),
            by_first: HashMap::new(),
            end: 0,
            holes: false,
        };
        dir.scan(upcase);
        dir
    }

    /// Slots in the folder's bytes.
    pub fn capacity(&self) -> usize {
        self.bytes.len() / SLOT
    }

    /// The bytes of `count` slots from `slot`.
    pub fn slots(&self, slot: usize, count: usize) -> Option<&[u8]> {
        let at = slot.checked_mul(SLOT)?;
        self.bytes
            .get(at..at.checked_add(count.checked_mul(SLOT)?)?)
    }

    /// The name units of the set starting at `first`, when it is well formed.
    pub fn set_name(&self, first: usize) -> Option<(Vec<u16>, usize)> {
        let head = self.slots(first, 2)?;
        let (primary, stream) = head.split_at(SLOT);
        if primary.first() != Some(&TYPE_FILE) || stream.first() != Some(&TYPE_STREAM) {
            return None;
        }
        let secondary = usize::from(primary.get(1).copied()?);
        let len = usize::from(stream.get(3).copied()?);
        let names = len.div_ceil(UNITS_PER_NAME);
        if !(2..=18).contains(&secondary) || len == 0 || names.saturating_add(1) > secondary {
            return None;
        }
        let mut units = Vec::with_capacity(len);
        for i in 0..names {
            let slot = self.slots(first.checked_add(2)?.checked_add(i)?, 1)?;
            if slot.first() != Some(&TYPE_NAME) {
                return None;
            }
            for k in 0..UNITS_PER_NAME {
                if units.len() < len {
                    let at = 2usize.checked_add(k.checked_mul(2)?)?;
                    let b = slot.get(at..at.checked_add(2)?)?;
                    units.push(u16::from_le_bytes([*b.first()?, *b.get(1)?]));
                }
            }
        }
        Some((units, secondary.saturating_add(1)))
    }

    /// Reads the names from the bytes.
    pub fn scan(&mut self, upcase: &Upcase) {
        self.items.clear();
        self.by_first.clear();
        self.end = self.capacity();
        self.holes = false;
        let mut i = 0usize;
        while i < self.capacity() {
            let t = type_at(&self.bytes, i);
            if t == 0 {
                self.end = i;
                break;
            }
            if t & 0x80 == 0 {
                self.holes = true;
                i = i.saturating_add(1);
                continue;
            }
            if t == TYPE_FILE
                && let Some((name, count)) = self.set_name(i)
            {
                let key = upcase.key(&name);
                if !self.items.contains_key(&key) {
                    self.by_first.insert(i, key.clone());
                    self.items.insert(key, Item { first: i, count });
                }
                i = i.saturating_add(count);
                continue;
                // A set that is not well formed: its primary is skipped.
            }
            i = i.saturating_add(1);
        }
    }

    /// The volume offset of `slot`.
    pub fn slot_offset(&self, slot: usize) -> Option<u64> {
        let mut at = u64::try_from(slot.checked_mul(SLOT)?).ok()?;
        for &(disk, len) in &self.runs {
            if at < len {
                return disk.checked_add(at);
            }
            at = at.checked_sub(len)?;
        }
        None
    }

    /// The slot at a volume offset, when it lies in the folder.
    pub fn slot_at(&self, off: u64) -> Option<usize> {
        let mut before = 0u64;
        for &(disk, len) in &self.runs {
            if let Some(rel) = off.checked_sub(disk)
                && rel < len
            {
                let byte = before.checked_add(rel)?;
                if !byte.is_multiple_of(SLOT as u64) {
                    return None;
                }
                return usize::try_from(byte.checked_div(SLOT as u64)?).ok();
            }
            before = before.checked_add(len)?;
        }
        None
    }

    /// The pieces of `len` bytes from byte `start`, as `(volume offset, range
    /// of the folder's bytes)`.
    pub fn pieces(&self, start: usize, len: usize) -> Vec<(u64, Range<usize>)> {
        let mut out = Vec::new();
        let (mut at, end) = (start as u64, (start as u64).saturating_add(len as u64));
        let mut base = 0u64;
        for &(disk, run) in &self.runs {
            let run_end = base.saturating_add(run);
            if at < run_end && end > base {
                let a = at.max(base);
                let b = end.min(run_end);
                out.push((
                    disk.saturating_add(a.saturating_sub(base)),
                    usize::try_from(a).unwrap_or(0)..usize::try_from(b).unwrap_or(0),
                ));
                at = b;
            }
            base = run_end;
        }
        out
    }

    /// Copies `bytes` over the slots from `slot` (kept in memory only).
    pub fn put(&mut self, slot: usize, bytes: &[u8]) {
        let at = slot.saturating_mul(SLOT);
        if let Some(dst) = self.bytes.get_mut(at..at.saturating_add(bytes.len())) {
            dst.copy_from_slice(bytes);
        }
    }

    /// Where `n` slots can go: a run of free slots (when one fits within one
    /// sector of `sector_slots` slots), else the unused tail, moved up to the
    /// next sector (when the set would cross one, or is longer than one) or
    /// cluster (`cluster_slots` slots) boundary so that a set never crosses
    /// one it need not. `None` when the folder has no room: it has to grow.
    pub fn find_room(&self, n: usize, sector_slots: usize, cluster_slots: usize) -> Option<usize> {
        let (s, c) = (sector_slots.max(1), cluster_slots.max(1));
        if self.holes && n <= s {
            let mut run = 0usize;
            for slot in 0..self.end {
                if type_at(&self.bytes, slot) & 0x80 == 0 {
                    run = run.saturating_add(1);
                    if run >= n {
                        let start = slot.saturating_add(1).saturating_sub(n);
                        if start.checked_div(s) == slot.checked_div(s) {
                            return Some(start);
                        }
                    }
                } else {
                    run = 0;
                }
            }
        }
        let mut start = self.end;
        let up = |at: usize, to: usize| at.div_ceil(to).saturating_mul(to);
        if (n <= s && start.checked_rem(s).unwrap_or(0).saturating_add(n) > s)
            || (n > s && !start.is_multiple_of(s))
        {
            start = up(start, s);
        }
        if n <= c && start.checked_rem(c).unwrap_or(0).saturating_add(n) > c {
            start = up(start, c);
        }
        (start.saturating_add(n) <= self.capacity()).then_some(start)
    }

    /// Records a set placed at `first` (`count` slots) under `key`.
    pub fn add_item(&mut self, key: Vec<u16>, first: usize, count: usize) {
        self.by_first.insert(first, key.clone());
        self.items.insert(key, Item { first, count });
        self.end = self.end.max(first.saturating_add(count));
    }

    /// Forgets the set whose first slot is `first`.
    pub fn remove_item(&mut self, first: usize) {
        if let Some(key) = self.by_first.remove(&first)
            && self.items.get(&key).is_some_and(|i| i.first == first)
        {
            self.items.remove(&key);
        }
    }

    /// The set whose first slot is `first`.
    pub fn item_at(&self, first: usize) -> Option<Item> {
        self.by_first
            .get(&first)
            .and_then(|k| self.items.get(k))
            .copied()
    }

    /// Adds clusters to the folder (zeroed on the medium by the caller).
    pub fn extend(&mut self, new: &[(u32, u64)], cluster_size: u64) {
        for &(c, disk) in new {
            self.clusters.push(c);
            self.bytes.resize(
                self.bytes
                    .len()
                    .saturating_add(usize::try_from(cluster_size).unwrap_or(0)),
                0,
            );
            match self.runs.last_mut() {
                Some((d, l)) if d.checked_add(*l) == Some(disk) => {
                    *l = l.saturating_add(cluster_size)
                }
                _ => self.runs.push((disk, cluster_size)),
            }
        }
    }

    /// Bytes of the folder.
    pub fn len(&self) -> u64 {
        self.bytes.len() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::super::entries::{ATTR_ARCHIVE, Fields, Stamp, build_set};
    use super::super::upcase::small_table;
    use super::*;

    fn set(name: &str) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let t = Stamp {
            packed: 0x5d82_a822,
            tenths: 0,
            offset: 0x80,
        };
        let f = Fields {
            attr: ATTR_ARCHIVE,
            created: t,
            modified: t,
            accessed: t,
            flags: 3,
            first: 0,
            len: 0,
        };
        build_set(&units, 0, &f)
    }

    #[test]
    fn a_folder_is_indexed_and_rooms_are_found() {
        let up = Upcase::parse(&small_table()).unwrap();
        let mut bytes = vec![0u8; 16 * SLOT];
        let (a, b, c) = (set("abc"), set("second"), set("third"));
        bytes[..a.len()].copy_from_slice(&a);
        bytes[3 * SLOT..3 * SLOT + b.len()].copy_from_slice(&b);
        bytes[6 * SLOT..6 * SLOT + c.len()].copy_from_slice(&c);
        // Delete the middle one.
        for s in 3..6 {
            bytes[s * SLOT] &= 0x7F;
        }
        let dir = Dir::new(vec![2], bytes, vec![(4096, 16 * SLOT as u64)], true, &up);
        assert_eq!(dir.items.len(), 2);
        assert!(
            dir.items
                .contains_key(&up.key(&"ABC".encode_utf16().collect::<Vec<_>>()))
        );
        assert_eq!(dir.end, 9);
        assert!(dir.holes);
        // The hole of three slots takes a set of three; a larger one goes to the tail.
        assert_eq!(dir.find_room(3, 16, 16), Some(3));
        assert_eq!(dir.find_room(4, 16, 16), Some(9));
        assert_eq!(dir.find_room(8, 16, 16), None);
        assert_eq!(dir.slot_offset(2), Some(4096 + 64));
        assert_eq!(dir.slot_at(4096 + 64), Some(2));
        assert_eq!(dir.slot_at(4096 + 65), None);
    }

    #[test]
    fn a_hole_must_lie_in_one_sector() {
        let up = Upcase::parse(&small_table()).unwrap();
        let mut bytes = vec![0u8; 16 * SLOT];
        // Slots 2..6 deleted with a four-slot sector: 3 slots at 2 cross 4.
        for s in 0..8 {
            bytes[s * SLOT] = 0xC1;
        }
        for s in 2..6 {
            bytes[s * SLOT] = 0x41;
        }
        let dir = Dir::new(vec![2], bytes, vec![(0, 16 * SLOT as u64)], true, &up);
        assert_eq!(dir.find_room(2, 4, 16), Some(2));
        // Three slots do not fit in one sector of the hole: the tail.
        assert_eq!(dir.find_room(3, 4, 16), Some(8));
    }
}

// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The consistency check: the boot region's checksum, the up-case table, every
//! folder from the root with its sets, every cluster chain, and the
//! allocation bitmap against what the chains own.
//!
//! A [`ProblemKind::Leftover`] is what a write that was cut off may leave and
//! a checker (or the next write) puts right without losing a file's
//! contents: clusters marked used that nothing owns, FAT entries of clusters
//! nobody owns, entries of a set whose primary entry is not in use, a chain
//! longer than its file, `VolumeDirty`. Everything else is
//! [`ProblemKind::Damage`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use atlas_fat::chain::Chain;
use atlas_fs_core::error::Result;
use atlas_fs_core::fs::{CheckReport, ProblemKind};
use atlas_fs_core::io::block::BlockSource;

use super::entries::{UNITS_PER_NAME, set_checksum};
use super::upcase::{Upcase, table_checksum};
use crate::boot::{self, FLAG_MEDIA_FAILURE, FLAG_VOLUME_DIRTY, Geometry};
use crate::dir::{Meta, SLOT, TYPE_FILE, TYPE_NAME, TYPE_STREAM, find_bitmap, find_upcase};
use crate::table::{ExTable, Next, follow};

use ProblemKind::{Damage, Leftover};

/// FAT bytes read at once.
const PIECE: usize = 1 << 16;
/// Most bytes of one folder read.
const MAX_DIR: u64 = crate::MAX_DIR_BYTES;

/// Checks the exFAT volume in `source`. Never writes. Fails only when the
/// volume cannot be read at all (its boot sector, its FAT, a device error).
pub fn check(source: Arc<dyn BlockSource>) -> Result<CheckReport> {
    Ok(inspect(source, false, &[])?.report)
}

/// What a check found, with what a repair needs.
pub(super) struct Inspection {
    pub report: CheckReport,
    /// One bit per cluster that something owns (or that is reserved).
    used: Vec<u64>,
    /// The walk may not have reached everything that is in use (a folder it
    /// could not read in full, an entry of a kind it does not follow), so
    /// "nothing owns it" is not to be acted on.
    pub unsure: bool,
    /// Damage other than clusters that are owned but free in the bitmap.
    pub other_damage: bool,
}

impl Inspection {
    /// True when something owns `cluster` or it is reserved.
    pub fn is_used(&self, cluster: u32) -> bool {
        bit_set(&self.used, cluster)
    }
}

fn bit_set(bits: &[u64], c: u32) -> bool {
    usize::try_from(c / 64)
        .ok()
        .and_then(|i| bits.get(i))
        .is_some_and(|w| w >> (c % 64) & 1 == 1)
}

/// As [`check`]. `mounted` says the volume is mounted writable by the caller:
/// `VolumeDirty` is expected then. `reserved` clusters are kept by something
/// outside the file system (BitLocker To Go) and are never lost.
pub(super) fn inspect(
    source: Arc<dyn BlockSource>,
    mounted: bool,
    reserved: &[u32],
) -> Result<Inspection> {
    let mut sector = [0u8; boot::BOOT_LEN];
    let have = usize::try_from(source.len()).map_or(sector.len(), |l| l.min(sector.len()));
    if let Some(dst) = sector.get_mut(..have) {
        source.read_at(0, dst)?;
    }
    let geo = boot::parse(sector.get(..have).unwrap_or(&[]))?;
    let table = ExTable::load(Arc::clone(&source), &geo)?;
    let words = usize::try_from(geo.cluster_count.saturating_add(2) / 64)
        .unwrap_or(0)
        .saturating_add(1);
    let mut walk = Walk {
        source: &source,
        geo: &geo,
        table: &table,
        used: vec![0u64; words],
        report: CheckReport::default(),
        upcase: None,
        heads: HashMap::new(),
        reserved,
        unsure: false,
        other_damage: false,
        system_entries: 0,
    };
    walk.boot(&sector, mounted)?;
    walk.tree()?;
    Ok(Inspection {
        report: walk.report,
        used: walk.used,
        unsure: walk.unsure,
        other_damage: walk.other_damage,
    })
}

struct Walk<'a> {
    source: &'a Arc<dyn BlockSource>,
    geo: &'a Geometry,
    table: &'a ExTable,
    /// One bit per cluster that something owns.
    used: Vec<u64>,
    report: CheckReport,
    upcase: Option<Upcase>,
    /// The first cluster of each item to what its set says, to tell one item
    /// listed twice (a cut-off rename) from two that share clusters.
    heads: HashMap<u32, (u64, u8, u16)>,
    reserved: &'a [u32],
    unsure: bool,
    other_damage: bool,
    /// Bitmap and up-case entries met: more than the root's two means a
    /// cluster run the walk does not follow.
    system_entries: u32,
}

/// A folder to read.
struct Folder {
    first: u32,
    contiguous: bool,
    len: u64,
    path: String,
}

impl Walk<'_> {
    fn add(&mut self, kind: ProblemKind, message: String) {
        if kind == Damage {
            self.other_damage = true;
        }
        self.report.add(kind, message);
    }

    fn is_used(&self, c: u32) -> bool {
        bit_set(&self.used, c)
    }

    /// Marks a cluster as owned; false when something owned it already.
    fn claim(&mut self, c: u32) -> bool {
        let i = usize::try_from(c / 64).unwrap_or(usize::MAX);
        match self.used.get_mut(i) {
            Some(w) => {
                let was = *w >> (c % 64) & 1 == 1;
                *w |= 1 << (c % 64);
                !was
            }
            None => false,
        }
    }

    /// The boot sector's checksum region and flags.
    fn boot(&mut self, sector: &[u8], mounted: bool) -> Result<()> {
        let flags = u16::from_le_bytes([
            sector.get(106).copied().unwrap_or(0),
            sector.get(107).copied().unwrap_or(0),
        ]);
        if flags & FLAG_VOLUME_DIRTY != 0 && !mounted {
            self.add(
                Leftover,
                "the volume is marked not cleanly unmounted".to_owned(),
            );
        }
        if flags & FLAG_MEDIA_FAILURE != 0 {
            self.add(Leftover, "the volume notes a medium failure".to_owned());
        }
        // The checksum of sectors 0 to 10 (without VolumeFlags and
        // PercentInUse) against the repeated word of sector 11.
        let bps = u64::from(self.geo.bytes_per_sector);
        let mut region = vec![0u8; usize::try_from(bps.saturating_mul(12)).unwrap_or(0)];
        if self.source.len() >= bps.saturating_mul(12) {
            self.source.read_at(0, &mut region)?;
            let mut sum = 0u32;
            for (i, &b) in region
                .iter()
                .take(usize::try_from(bps.saturating_mul(11)).unwrap_or(0))
                .enumerate()
            {
                if i == 106 || i == 107 || i == 112 {
                    continue;
                }
                sum = (if sum & 1 != 0 { 0x8000_0000u32 } else { 0 })
                    .wrapping_add(sum >> 1)
                    .wrapping_add(u32::from(b));
            }
            let stored = region
                .get(usize::try_from(bps.saturating_mul(11)).unwrap_or(0)..)
                .and_then(|s| s.get(..4))
                .and_then(|s| <[u8; 4]>::try_from(s).ok())
                .map_or(0, u32::from_le_bytes);
            if stored != sum {
                self.add(
                    Damage,
                    format!("the boot region's checksum is {stored:#x}, not {sum:#x}"),
                );
            }
        }
        Ok(())
    }

    /// The bytes of a folder.
    fn folder_bytes(&mut self, f: &Folder) -> Result<Vec<u8>> {
        let cs = u64::from(self.geo.cluster_size);
        let clusters = if f.first == self.geo.root_cluster {
            MAX_DIR.checked_div(cs).unwrap_or(0)
        } else {
            f.len.div_ceil(cs).max(1)
        };
        let chain = if f.contiguous {
            let at = self
                .geo
                .cluster_offset(f.first)
                .filter(|_| {
                    u64::from(f.first).saturating_add(clusters)
                        <= u64::from(self.geo.last_cluster()).saturating_add(1)
                })
                .ok_or_else(|| atlas_fs_core::error::Error::NotFound {
                    node: u64::from(f.first),
                })?;
            Chain::region(
                Arc::clone(self.source),
                at,
                clusters.saturating_mul(cs).min(MAX_DIR),
            )
        } else {
            let c = follow(
                self.geo,
                self.table,
                Arc::clone(self.source),
                f.first,
                clusters,
            )?;
            if f.first == self.geo.root_cluster {
                c
            } else {
                c.with_size(clusters.saturating_mul(cs).min(MAX_DIR))
            }
        };
        if let Some(d) = chain.broken() {
            self.add(
                Damage,
                format!("{}: the folder's chain is broken: {d}", f.path),
            );
        }
        let len = usize::try_from(chain.len().min(MAX_DIR)).unwrap_or(0);
        // What the folder lists past what is read is not walked.
        if f.len > MAX_DIR && f.first != self.geo.root_cluster {
            self.unsure = true;
        }
        let mut bytes = vec![0u8; len];
        if chain.read_at(0, &mut bytes).is_err() {
            bytes.clear();
            self.unsure = true;
        }
        Ok(bytes)
    }

    /// Claims the clusters a chain of `n` clusters from `first` owns.
    fn claim_chain(&mut self, what: &str, first: u32, contiguous: bool, n: u64, exact: bool) {
        if n == 0 {
            return;
        }
        let last = u64::from(self.geo.last_cluster());
        if first < 2 || u64::from(first) > last {
            self.add(
                Damage,
                format!("{what}: first cluster {first} is outside the heap"),
            );
            return;
        }
        let mut cur = first;
        for i in 0..n {
            if !self.claim(cur) {
                self.add(
                    Damage,
                    format!("{what}: cluster {cur} belongs to more than one item"),
                );
                return;
            }
            let more = i.saturating_add(1) < n;
            if contiguous {
                if more {
                    let next = u64::from(cur).saturating_add(1);
                    match u32::try_from(next).ok().filter(|_| next <= last) {
                        Some(c) => cur = c,
                        None => {
                            self.add(Damage, format!("{what}: the run goes past the heap"));
                            return;
                        }
                    }
                }
                continue;
            }
            match self.table.next(cur) {
                Ok(Next::Data(c)) if more => cur = c,
                Ok(Next::End) if !more => {}
                Ok(Next::Data(_)) => {
                    if exact {
                        // The tail is no one's, but a repair would have to cut it off the
                        // FAT too: left for a checker.
                        self.unsure = true;
                        self.add(
                            Leftover,
                            format!("{what}: the chain is longer than the size says"),
                        );
                    }
                }
                Ok(Next::End) => {
                    self.add(
                        Damage,
                        format!("{what}: the chain ends before the size does"),
                    );
                    return;
                }
                _ => {
                    self.add(
                        Damage,
                        format!("{what}: the chain runs into a free, bad or invalid cluster"),
                    );
                    return;
                }
            }
        }
    }

    fn tree(&mut self) -> Result<()> {
        let root = Folder {
            first: self.geo.root_cluster,
            contiguous: false,
            len: 0,
            path: "/".to_owned(),
        };
        let root_bytes = self.folder_bytes(&root)?;
        let (bm_first, bm_len) = find_bitmap(&root_bytes).unwrap_or((0, 0));
        let upcase_entry = find_upcase(&root_bytes);
        // The root's own clusters, by the chain it has.
        let mut cur = self.geo.root_cluster;
        let mut n = 0u64;
        loop {
            if !self.claim(cur) {
                self.add(Damage, "the root folder's chain loops".to_owned());
                break;
            }
            n = n.saturating_add(1);
            if n.saturating_mul(u64::from(self.geo.cluster_size)) > MAX_DIR {
                // Entries past what is read are not walked.
                self.unsure = true;
            }
            match self.table.next(cur) {
                Ok(Next::Data(c)) if n <= u64::from(self.geo.cluster_count) => cur = c,
                _ => break,
            }
        }
        let cs = u64::from(self.geo.cluster_size);
        let mut bitmap_bytes = Vec::new();
        if bm_first >= 2 {
            let clusters = bm_len.div_ceil(cs);
            self.claim_chain("the allocation bitmap", bm_first, false, clusters, false);
            let chain = follow(
                self.geo,
                self.table,
                Arc::clone(self.source),
                bm_first,
                clusters,
            )?
            .with_size(bm_len);
            bitmap_bytes = vec![0u8; usize::try_from(bm_len.min(1 << 28)).unwrap_or(0)];
            if chain.read_at(0, &mut bitmap_bytes).is_err() {
                bitmap_bytes.clear();
            }
        } else {
            self.add(
                Damage,
                "the root folder has no allocation bitmap".to_owned(),
            );
        }
        if let Some((sum, first, len)) = upcase_entry {
            let clusters = len.div_ceil(cs);
            self.claim_chain("the up-case table", first, true, clusters, false);
            if let Some(at) = self.geo.cluster_offset(first)
                && len <= super::upcase::MAX_TABLE_BYTES
            {
                let mut bytes = vec![0u8; usize::try_from(len).unwrap_or(0)];
                if self.source.read_at(at, &mut bytes).is_ok() {
                    if table_checksum(&bytes) != sum {
                        self.add(Damage, "the up-case table's checksum is wrong".to_owned());
                    }
                    self.upcase = Upcase::parse(&bytes);
                }
            }
        } else {
            self.add(Damage, "the root folder has no up-case table".to_owned());
        }
        let mut queue = vec![root];
        let mut folders = 0usize;
        while let Some(f) = queue.pop() {
            folders = folders.saturating_add(1);
            if folders > 1 << 20 {
                self.add(Damage, "more than a million folders".to_owned());
                break;
            }
            let bytes = if f.first == self.geo.root_cluster {
                root_bytes.clone()
            } else {
                self.folder_bytes(&f)?
            };
            self.folder(&f, &bytes, &mut queue);
        }
        // Kept by something outside the file system: never lost, whatever the walk found.
        for &cluster in self.reserved {
            self.claim(cluster);
        }
        self.bitmap(&bitmap_bytes);
        self.fat_leftovers()?;
        Ok(())
    }

    /// Reads the sets of one folder.
    fn folder(&mut self, f: &Folder, bytes: &[u8], queue: &mut Vec<Folder>) {
        let slots: Vec<&[u8]> = bytes
            .as_chunks::<SLOT>()
            .0
            .iter()
            .map(|s| s.as_slice())
            .collect();
        let mut names: HashSet<Vec<u16>> = HashSet::new();
        let mut i = 0usize;
        while let Some(&slot) = slots.get(i) {
            let t = slot.first().copied().unwrap_or(0);
            if t == 0 {
                break;
            }
            if t == TYPE_STREAM || t == TYPE_NAME {
                self.add(
                    Leftover,
                    format!("{}: an entry at slot {i} belongs to no set", f.path),
                );
                i = i.saturating_add(1);
                continue;
            }
            if t != TYPE_FILE {
                i = i.saturating_add(1);
                continue;
            }
            let count = usize::from(slot.get(1).copied().unwrap_or(0));
            let Some(set_slots) = slots.get(i..i.saturating_add(count).saturating_add(1)) else {
                self.add(
                    Damage,
                    format!("{}: a set at slot {i} runs past the folder", f.path),
                );
                break;
            };
            let set: Vec<u8> = set_slots.iter().flat_map(|s| s.iter().copied()).collect();
            let at = i;
            i = i.saturating_add(count).saturating_add(1);
            self.report.checked = self.report.checked.saturating_add(1);
            if !(2..=18).contains(&count) {
                self.add(
                    Damage,
                    format!(
                        "{}: a set at slot {at} has {count} secondary entries",
                        f.path
                    ),
                );
                continue;
            }
            let stream = set.get(SLOT..2 * SLOT).unwrap_or(&[]);
            let Some(meta) = Meta::parse(set.get(..SLOT).unwrap_or(&[]), stream) else {
                self.add(
                    Damage,
                    format!("{}: the set at slot {at} has no stream entry", f.path),
                );
                continue;
            };
            let name_len = usize::from(stream.get(3).copied().unwrap_or(0));
            let name_entries = name_len.div_ceil(UNITS_PER_NAME);
            let mut units: Vec<u16> = Vec::with_capacity(name_len);
            let mut named = name_len > 0 && name_entries.saturating_add(1) <= count;
            for k in 0..name_entries {
                let s = set
                    .get(k.saturating_add(2).saturating_mul(SLOT)..)
                    .and_then(|s| s.get(..SLOT))
                    .unwrap_or(&[]);
                if s.first() != Some(&TYPE_NAME) {
                    named = false;
                    break;
                }
                for pair in s.get(2..).unwrap_or(&[]).as_chunks::<2>().0 {
                    if units.len() < name_len {
                        units.push(u16::from_le_bytes(*pair));
                    }
                }
            }
            let shown = String::from_utf16_lossy(&units);
            let path = if f.path == "/" {
                format!("/{shown}")
            } else {
                format!("{}/{shown}", f.path)
            };
            if !named {
                self.add(Damage, format!("{path}: the name entries are not there"));
                continue;
            }
            let stored = u16::from_le_bytes([
                set.get(2).copied().unwrap_or(0),
                set.get(3).copied().unwrap_or(0),
            ]);
            if stored != set_checksum(&set) {
                self.add(Damage, format!("{path}: the set's checksum is wrong"));
            }
            let folded = self.upcase.as_ref().map(|up| {
                let hash = u16::from_le_bytes([
                    stream.get(4).copied().unwrap_or(0),
                    stream.get(5).copied().unwrap_or(0),
                ]);
                (hash == up.hash(&units), up.key(&units))
            });
            if let Some((hash_ok, key)) = folded {
                if !hash_ok {
                    self.add(Damage, format!("{path}: the name hash is wrong"));
                }
                if !names.insert(key) {
                    self.add(
                        Leftover,
                        format!("{path}: the name is listed twice in its folder (a cut-off overwrite of a set that straddles a sector leaves the old and the new)"),
                    );
                }
            }
            if meta.valid_len > meta.data_len {
                self.add(
                    Damage,
                    format!("{path}: the valid length passes the data length"),
                );
            }
            let cs = u64::from(self.geo.cluster_size);
            if meta.first_cluster >= 2 {
                let sig = (meta.data_len, meta.flags, meta.attr);
                match self.heads.get(&meta.first_cluster) {
                    Some(prev) if *prev == sig => {
                        self.add(
                            Leftover,
                            format!(
                                "{path}: the same item is listed under two names (a cut-off rename)"
                            ),
                        );
                        continue;
                    }
                    Some(_) => {}
                    None => {
                        self.heads.insert(meta.first_cluster, sig);
                    }
                }
            }
            if meta.is_dir() {
                if meta.data_len == 0 || !meta.data_len.is_multiple_of(cs) {
                    self.add(
                        Damage,
                        format!("{path}: the folder's length is not whole clusters"),
                    );
                    continue;
                }
                self.claim_chain(
                    &path,
                    meta.first_cluster,
                    meta.contiguous(),
                    meta.data_len.checked_div(cs).unwrap_or(0),
                    true,
                );
                queue.push(Folder {
                    first: meta.first_cluster,
                    contiguous: meta.contiguous(),
                    len: meta.data_len,
                    path,
                });
            } else if meta.data_len > 0 {
                self.claim_chain(
                    &path,
                    meta.first_cluster,
                    meta.contiguous(),
                    meta.data_len.div_ceil(cs),
                    true,
                );
            } else if meta.first_cluster != 0 {
                self.add(Leftover, format!("{path}: an empty file names a cluster"));
            } else if meta.contiguous() {
                self.add(
                    Leftover,
                    format!("{path}: an empty file says it has no FAT chain"),
                );
            }
        }
    }

    /// The bitmap against what is owned.
    fn bitmap(&mut self, bits: &[u8]) {
        if bits.is_empty() {
            return;
        }
        let total = self.geo.cluster_count;
        let mut lost = 0u64;
        let mut first_lost = 0u32;
        let mut unmarked = 0u64;
        let mut first_unmarked = 0u32;
        for c in 2..total.saturating_add(2) {
            let i = usize::try_from(c.saturating_sub(2)).unwrap_or(usize::MAX);
            let marked = bits.get(i / 8).is_some_and(|b| b >> (i % 8) & 1 == 1);
            let owned = self.is_used(c);
            if marked && !owned {
                lost = lost.saturating_add(1);
                if first_lost == 0 {
                    first_lost = c;
                }
            } else if owned && !marked {
                unmarked = unmarked.saturating_add(1);
                if first_unmarked == 0 {
                    first_unmarked = c;
                }
            }
        }
        if unmarked > 0 {
            self.add(
                Damage,
                format!(
                    "{unmarked} clusters are owned but free in the bitmap (the first is {first_unmarked})"
                ),
            );
        }
        if lost > 0 {
            self.add(
                Leftover,
                format!("{lost} clusters are marked used and nothing owns them (the first is {first_lost})"),
            );
        }
    }

    /// FAT entries of clusters nobody owns.
    fn fat_leftovers(&mut self) -> Result<()> {
        let total = u64::from(self.geo.cluster_count).saturating_add(2);
        let mut at = 0u64;
        let mut stale = 0u64;
        let mut first_stale = 0u32;
        let mut buf = vec![0u8; PIECE];
        while at < total {
            let take = total
                .saturating_sub(at)
                .min(u64::try_from(PIECE / 4).unwrap_or(0));
            let n = usize::try_from(take.saturating_mul(4)).unwrap_or(0);
            let Some(dst) = buf.get_mut(..n) else { break };
            self.source.read_at(
                self.geo.fat_offset.saturating_add(at.saturating_mul(4)),
                dst,
            )?;
            for (k, w) in dst.as_chunks::<4>().0.iter().enumerate() {
                let c =
                    u32::try_from(at.saturating_add(u64::try_from(k).unwrap_or(0))).unwrap_or(0);
                if c >= 2 && u32::from_le_bytes(*w) != 0 && !self.is_used(c) {
                    stale = stale.saturating_add(1);
                    if first_stale == 0 {
                        first_stale = c;
                    }
                }
            }
            at = at.saturating_add(take);
        }
        if stale > 0 {
            self.add(
                Leftover,
                format!("{stale} FAT entries of clusters nothing owns are not zero (the first is {first_stale})"),
            );
        }
        Ok(())
    }
}

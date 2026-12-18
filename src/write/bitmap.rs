// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The allocation bitmap, kept in memory. Bit 0 of byte 0 is cluster 2.

use std::sync::Arc;

use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};
use atlas_fs_core::io::block::BlockSource;

use crate::boot::Geometry;
use crate::table::{ExTable, follow};

/// Largest bitmap the writer holds in memory, in bytes.
pub const MAX_BITMAP_BYTES: u64 = 256 * 1024 * 1024;

/// One place the bitmap lies on the volume.
#[derive(Debug, Clone, Copy)]
struct Place {
    from: u64,
    disk: u64,
    len: u64,
}

/// The bitmap of a volume.
pub struct Bitmap {
    bits: Vec<u8>,
    clusters: u32,
    places: Vec<Place>,
}

fn bad(what: &'static str, kind: CorruptKind) -> Error {
    Corruption::new(what, Location::Unspecified, kind).into()
}

impl Bitmap {
    /// Reads the bitmap whose entry says `first` and `len`.
    pub fn load(
        source: &Arc<dyn BlockSource>,
        geo: &Geometry,
        table: &ExTable,
        first: u32,
        len: u64,
    ) -> Result<Self> {
        let need = u64::from(geo.cluster_count).div_ceil(8);
        if len < need {
            return Err(bad(
                "exFAT allocation bitmap",
                CorruptKind::Truncated {
                    needed: need,
                    available: len,
                },
            ));
        }
        if need > MAX_BITMAP_BYTES {
            return Err(Error::unsupported("a volume with this many clusters"));
        }
        let clusters = len.div_ceil(u64::from(geo.cluster_size));
        let chain = follow(geo, table, Arc::clone(source), first, clusters)?.with_size(len);
        if let Some(damage) = chain.broken() {
            return Err(damage.clone().into());
        }
        let places = chain
            .runs()
            .iter()
            .map(|r| Place {
                from: r.file_start,
                disk: r.disk,
                len: r.len,
            })
            .collect();
        let mut bits = vec![0u8; usize::try_from(need).unwrap_or(0)];
        chain.read_at(0, &mut bits)?;
        Ok(Self {
            bits,
            clusters: geo.cluster_count,
            places,
        })
    }

    fn bit(&self, cluster: u32) -> Option<bool> {
        let i = usize::try_from(cluster.checked_sub(2)?).ok()?;
        let byte = *self.bits.get(i.checked_div(8)?)?;
        Some(byte >> i.checked_rem(8)? & 1 == 1)
    }

    /// Clusters allocated.
    pub fn used(&self) -> u64 {
        let total = u64::from(self.clusters);
        let mut used = 0u64;
        for (i, &b) in self.bits.iter().enumerate() {
            let base = u64::try_from(i).unwrap_or(0).saturating_mul(8);
            let live = total.saturating_sub(base).min(8);
            let mask = if live >= 8 {
                0xFF
            } else {
                (1u8 << live).wrapping_sub(1)
            };
            used = used.saturating_add(u64::from((b & mask).count_ones()));
        }
        used
    }

    /// Clusters in the heap.
    pub fn clusters(&self) -> u32 {
        self.clusters
    }

    /// One past the last cluster number.
    fn end(&self) -> u32 {
        self.clusters.saturating_add(2)
    }

    /// The first run of `n` free clusters in `from..to` (cluster numbers).
    pub fn find_run(&self, n: u32, from: u32, to: u32) -> Option<u32> {
        let to = to.min(self.end());
        let mut start = from.max(2);
        let mut c = start;
        while c < to {
            let i = usize::try_from(c.saturating_sub(2)).ok()?;
            let byte = *self.bits.get(i / 8)?;
            if i % 8 == 0 && byte == 0xFF {
                c = c.saturating_add(8);
                start = c;
                continue;
            }
            if byte >> (i % 8) & 1 == 1 {
                c = c.saturating_add(1);
                start = c;
                continue;
            }
            c = c.saturating_add(1);
            if c.saturating_sub(start) >= n {
                return Some(start);
            }
        }
        None
    }

    /// True when the `n` clusters from `first` are all free and in the heap.
    pub fn is_free_run(&self, first: u32, n: u32) -> bool {
        first >= 2
            && first.checked_add(n).is_some_and(|e| e <= self.end())
            && (first..first.saturating_add(n)).all(|c| self.bit(c) == Some(false))
    }

    /// Free runs totalling `n` clusters (or fewer if the volume lacks them),
    /// looking from `hint` to the end and then from the start.
    pub fn free_runs(&self, n: u64, hint: u32) -> Vec<(u32, u32)> {
        let mut out: Vec<(u32, u32)> = Vec::new();
        let mut got = 0u64;
        for (lo, hi) in [(hint.max(2), self.end()), (2, hint.max(2).min(self.end()))] {
            let mut c = lo;
            while c < hi && got < n {
                let Some(i) = c.checked_sub(2).and_then(|i| usize::try_from(i).ok()) else {
                    break;
                };
                match self.bits.get(i / 8) {
                    Some(&0xFF) if i % 8 == 0 => {
                        c = c.saturating_add(8);
                        continue;
                    }
                    Some(&b) if b >> (i % 8) & 1 == 1 => {
                        c = c.saturating_add(1);
                        continue;
                    }
                    None => break,
                    Some(_) => {}
                }
                // A free cluster: extend the run as far as it goes.
                let first = c;
                let mut len = 0u32;
                while c < hi && got < n && self.bit(c) == Some(false) {
                    c = c.saturating_add(1);
                    len = len.saturating_add(1);
                    got = got.saturating_add(1);
                }
                match out.last_mut() {
                    Some(last) if last.0.checked_add(last.1) == Some(first) => {
                        last.1 = last.1.saturating_add(len);
                    }
                    _ => out.push((first, len)),
                }
            }
        }
        out
    }

    /// Sets or clears `n` bits from `first` and returns what to write to the
    /// medium: `(disk offset, bytes)`.
    pub fn set(&mut self, first: u32, n: u32, used: bool) -> Vec<(u64, Vec<u8>)> {
        let Some(lo_bit) = first.checked_sub(2).and_then(|b| usize::try_from(b).ok()) else {
            return Vec::new();
        };
        let n = usize::try_from(n).unwrap_or(0);
        let hi_bit = lo_bit.saturating_add(n);
        for bit in lo_bit..hi_bit {
            if let Some(byte) = self.bits.get_mut(bit / 8) {
                if used {
                    *byte |= 1 << (bit % 8);
                } else {
                    *byte &= !(1 << (bit % 8));
                }
            }
        }
        if n == 0 {
            return Vec::new();
        }
        let lo = lo_bit / 8;
        let hi = (hi_bit.saturating_sub(1)) / 8;
        self.pieces(lo, hi)
    }

    /// The on-disk pieces that hold the bits of every `(first, count)` run, each byte once.
    pub fn pieces_of(&self, runs: &[(u32, u32)]) -> Vec<(u64, Vec<u8>)> {
        let mut spans: Vec<(usize, usize)> = runs
            .iter()
            .filter_map(|&(first, n)| {
                let lo = usize::try_from(first.checked_sub(2)?).ok()?;
                let hi = lo.checked_add(usize::try_from(n).ok()?.checked_sub(1)?)?;
                Some((lo / 8, hi / 8))
            })
            .collect();
        spans.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (lo, hi) in spans {
            match merged.last_mut() {
                Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        merged
            .into_iter()
            .flat_map(|(lo, hi)| self.pieces(lo, hi))
            .collect()
    }

    /// The on-disk pieces for bitmap bytes `lo..=hi`.
    fn pieces(&self, lo: usize, hi: usize) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        let (lo, hi) = (lo as u64, hi as u64);
        for p in &self.places {
            let (a, b) = (
                p.from.max(lo),
                p.from.saturating_add(p.len).min(hi.saturating_add(1)),
            );
            if a >= b {
                continue;
            }
            let src = self
                .bits
                .get(usize::try_from(a).unwrap_or(0)..usize::try_from(b).unwrap_or(0))
                .unwrap_or(&[]);
            out.push((
                p.disk.saturating_add(a.saturating_sub(p.from)),
                src.to_vec(),
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap(clusters: u32) -> Bitmap {
        Bitmap {
            bits: vec![0; usize::try_from(clusters.div_ceil(8)).unwrap()],
            clusters,
            places: vec![Place {
                from: 0,
                disk: 1000,
                len: 4096,
            }],
        }
    }

    #[test]
    fn runs_are_found_marked_and_counted() {
        let mut b = bitmap(100);
        assert_eq!(b.find_run(5, 2, 102), Some(2));
        let w = b.set(2, 5, true);
        assert_eq!(w, vec![(1000, vec![0b0001_1111])]);
        assert_eq!(b.used(), 5);
        assert_eq!(b.find_run(5, 2, 102), Some(7));
        assert!(b.is_free_run(7, 3));
        assert!(!b.is_free_run(6, 3));
        // A full byte is skipped quickly and a gap in the middle is found.
        b.set(7, 20, true);
        b.set(15, 3, false);
        assert_eq!(b.find_run(3, 2, 102), Some(15));
        assert_eq!(b.find_run(4, 2, 102), Some(27));
        // Nothing past the end.
        assert_eq!(b.find_run(80, 2, 102), None);
        assert_eq!(b.find_run(1, 101, 500), Some(101));
        assert_eq!(b.find_run(1, 102, 500), None);
        // Bits past the cluster count are not counted.
        b.bits[12] = 0xFF;
        assert_eq!(b.used(), 5 + 20 - 3 + 4);
    }

    #[test]
    fn free_runs_wrap_and_merge() {
        let mut b = bitmap(40);
        b.set(2, 10, true);
        b.set(20, 5, true);
        let runs = b.free_runs(15, 30);
        // From 30 to the end (12), then 3 from the start.
        assert_eq!(runs, vec![(30, 12), (12, 3)]);
        let all = b.free_runs(1000, 2);
        assert_eq!(all.iter().map(|r| u64::from(r.1)).sum::<u64>(), 40 - 15);
    }

    #[test]
    fn a_write_that_spans_bytes_reports_each_piece() {
        let mut b = bitmap(100);
        b.places = vec![
            Place {
                from: 0,
                disk: 500,
                len: 4,
            },
            Place {
                from: 4,
                disk: 9000,
                len: 4096,
            },
        ];
        let w = b.set(2 + 28, 12, true);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].0, 500 + 3);
        assert_eq!(w[1].0, 9000);
    }
}

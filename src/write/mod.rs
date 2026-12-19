// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Writing exFAT volumes.
//!
//! [`mount_writable`] gives an [`ExFatWrite`]: the volume as a [`FileSystem`]
//! (the reader of this crate, sharing the writer's FAT) and as a
//! [`FileSystemWrite`].
//!
//! **Crash order.** exFAT has no journal, so every operation orders its
//! writes so that a cut leaves only what a checker repairs without losing a
//! file: clusters are marked in the allocation bitmap (and in the FAT when
//! the file is not contiguous) before data is written, data before the
//! entry set, and the set last. A set is written so that one sector write
//! makes it appear: it is padded to start in a sector it fits in, and the
//! sector with its primary entry goes last when it spans two. A remove clears
//! the in-use bits of the set first (the primary first when it spans two
//! sectors) and frees the clusters after. The checksum of an edited set
//! changes in the same write as its fields. A contiguous folder that has to
//! become a chain gets its FAT entries written while it still says "no FAT
//! chain", and the flag is cleared by the write that edits the set.
//!
//! `VolumeDirty` is set while the volume is mounted writable and cleared by
//! [`FileSystemWrite::close`], with `PercentInUse`; both lie outside the boot
//! checksum, so the checksum region is never rewritten.
//!
//! **Repair.** [`mount_writable`] checks the whole volume first and refuses one
//! with damage (a chain that runs into a free cluster, two files in one
//! cluster, a wrong set checksum). With a [`RepairJournal`] in
//! [`WriteOptions`], the first change also puts right small faults of the
//! allocation, and nothing more: clusters the bitmap marks used that nothing
//! owns are freed, FAT links and end marks of clusters nothing owns are zeroed,
//! and clusters that files own but the bitmap marks free are marked used.
//! Clusters marked bad and reserved ones are never freed, and nothing is freed
//! when the walk may have missed something (a live entry past a folder's end,
//! an entry of a kind it does not follow, a chain longer than its file). The
//! journal keeps the bitmap bytes and FAT entries as they were before anything
//! changes. Without a journal nothing is repaired, and a volume whose bitmap
//! marks a file's cluster free is refused (as it is when the journal cannot
//! keep the old bytes: each change then fails). The journal does not keep a
//! freed cluster's data: a later write may reuse it. `PercentInUse`, the only
//! free count exFAT keeps, is written at [`FileSystemWrite::close`].
//!
//! **Node ids** are the volume offset of the set's primary entry, as in the
//! reader. A rename or move that has to put the set somewhere else gives it a
//! new id.

mod bitmap;
mod check;
mod dirs;
mod entries;
#[cfg(test)]
mod health_tests;
pub mod names;
#[cfg(test)]
mod repair_tests;
#[cfg(test)]
mod tests;
mod upcase;

use std::collections::{HashMap, HashSet};
use std::ops::{ControlFlow, Range};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub use check::check;

use atlas_fs_core::capability::Capabilities;
use atlas_fs_core::error::{CorruptKind, Corruption, Error, IoContext, Location, Result};
use atlas_fs_core::fs::{
    AllocationMap, Allowed, CheckReport, DirStream, Extent, FileAttributes, FileSystem,
    FileSystemWrite, Metadata, NewTimes, NodeId, SetTimes, Stream, Timestamp, VolumeHealth,
    VolumeIdentity, VolumeInfo, VolumeUuid, WriteSupport,
};
use atlas_fs_core::io::block::{BlockSource, BlockTarget};
use atlas_fs_core::repair::{RepairJournal, Saved};

use crate::ExFat;
use crate::boot::{FLAG_VOLUME_DIRTY, Geometry, PERCENT_IN_USE_AT, VOLUME_FLAGS_AT};
use crate::dir::{
    ATTR_DIRECTORY, ATTR_HIDDEN, ATTR_SYSTEM, FLAG_NO_FAT_CHAIN, Meta, SLOT, find_bitmap,
    find_upcase,
};
use crate::health;
use crate::table::{ExTable, Next};
use bitmap::Bitmap;
use dirs::{Dir, MAX_BYTES};
use entries::{
    ATTR_ARCHIVE, ATTR_READ_ONLY, FLAG_ALLOC, Fields, Stamp, UNITS_PER_NAME, build_set,
    set_checksum, slots_for, stamp_of,
};
use upcase::{Upcase, table_checksum};
// What the test volume builder lays out.
#[cfg(any(test, feature = "test-util"))]
pub(crate) use upcase::{small_table, table_checksum as table_checksum_of};

/// Bytes of file data written at once.
const CHUNK: usize = 1 << 20;
/// Folders kept in memory besides the root.
const KEEP_DIRS: usize = 8;
/// Bytes of the root folder read at mount to find the system entries.
const ROOT_SCAN: u64 = 64 * 1024;
/// The end-of-chain mark of the FAT.
const EOC: u32 = 0xFFFF_FFFF;

/// How the volume is mounted for writing.
#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    /// Seconds to add to UTC for the local time exFAT stores (the offset is
    /// stored beside it).
    pub utc_offset_secs: i32,
    /// Byte ranges of the volume that something else keeps: BitLocker To Go's three metadata
    /// blocks and the stored copy of its first sectors, when the volume is the one inside
    /// BitLocker. Windows keeps each as a file under `System Volume Information` (`FVE2.{...}`,
    /// measured, Windows 11), so the allocator never hands them out; mounting refuses a volume
    /// where one is free in the bitmap, which would let a write overwrite BitLocker's data.
    pub reserved: Vec<Range<u64>>,
    /// Where the old bytes of a repair are kept. `None` (the default): the writer repairs
    /// nothing. See the module documentation for what it repairs.
    pub repair: Option<Arc<dyn RepairJournal>>,
}

impl WriteOptions {
    /// Options for a volume in the time zone `utc_offset_secs` east of UTC.
    pub fn new(utc_offset_secs: i32) -> Self {
        Self {
            utc_offset_secs,
            reserved: Vec::new(),
            repair: None,
        }
    }

    /// The same options with a journal for repairs, which allows them.
    #[must_use]
    pub fn with_repair(mut self, journal: Arc<dyn RepairJournal>) -> Self {
        self.repair = Some(journal);
        self
    }

    /// The same options for a volume inside BitLocker, whose `reserved` ranges (of the decrypted
    /// volume) must be marked used in the file system.
    #[must_use]
    pub fn under_bitlocker(mut self, reserved: Vec<Range<u64>>) -> Self {
        self.reserved = reserved;
        self
    }
}

fn refuse(reason: &'static str) -> Error {
    Error::ReadOnly {
        reason: reason.into(),
    }
}

fn corrupt(what: &'static str, kind: CorruptKind) -> Error {
    Corruption::new(what, Location::Unspecified, kind).into()
}

/// What a folder's set said: whether it is contiguous and its length.
#[derive(Debug, Clone, Copy)]
struct Shape {
    contiguous: bool,
    len: u64,
}

struct State {
    dirs: HashMap<u32, Dir>,
    /// Folder cluster to the key (first cluster) of the folder that owns it.
    owners: HashMap<u32, u32>,
    /// What each known folder's set said.
    shapes: HashMap<u32, Shape>,
    /// Folder key to the key of the folder that lists it.
    parents: HashMap<u32, u32>,
    bitmap: Bitmap,
    /// Where to look for free clusters first.
    hint: u32,
    /// Clusters in use, kept as operations change them.
    used: u64,
    closed: bool,
    /// What the mount's check found to put right, until the first change does.
    repair: Option<check::Inspection>,
}

/// An exFAT volume mounted for writing.
pub struct ExFatWrite {
    reader: ExFat,
    target: Arc<dyn BlockTarget>,
    geo: Geometry,
    table: Arc<ExTable>,
    opts: WriteOptions,
    upcase: Upcase,
    /// The clusters of [`WriteOptions::reserved`].
    reserved: Vec<u32>,
    /// A short name for the volume in the repair journal.
    label: String,
    state: Mutex<State>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ExFatWrite>();
};

/// Mounts the exFAT volume in `target` for writing, after checking all of it
/// (see the module documentation). Nothing is written to a
/// volume that is refused; a volume that is mounted gets `VolumeDirty` until
/// [`FileSystemWrite::close`].
///
/// Refused, with a reason: a volume not cleanly unmounted or with a medium
/// failure noted (a checker has to run first), TexFAT (two FATs), an up-case
/// table whose checksum is wrong, a medium shorter than the volume, and a
/// volume the check finds damaged.
pub fn mount_writable(target: Arc<dyn BlockTarget>, opts: WriteOptions) -> Result<ExFatWrite> {
    let writer = open_checked(target, opts)?;
    writer.examine()?;
    writer.set_dirty(true)?;
    Ok(writer)
}

/// A view of a source that refuses every write, so that [`write_check`] cannot write.
struct ReadOnlyView(Arc<dyn BlockSource>);

impl BlockSource for ReadOnlyView {
    fn len(&self) -> u64 {
        self.0.len()
    }
    fn sector_size(&self) -> u32 {
        self.0.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.0.read_at(offset, buf)
    }
}

impl BlockTarget for ReadOnlyView {
    fn write_at(&self, _: u64, _: &[u8]) -> Result<()> {
        Err(refuse("this view only reads"))
    }
    fn flush(&self) -> Result<()> {
        Ok(())
    }
}

/// Why the exFAT volume in `source` cannot be written, by reading only: the refusals of
/// [`mount_writable`] (not removed cleanly or a medium failure, TexFAT, a damaged up-case table,
/// a medium shorter than the volume), without the `VolumeDirty` mark it then writes. `Ok` when
/// writing can be turned on.
///
/// # Errors
///
/// The reason the volume is refused, as [`mount_writable`] gives it.
pub fn write_check(source: Arc<dyn BlockSource>) -> Result<()> {
    write_check_with(source, WriteOptions::default())
}

/// [`write_check`] for the options the mount will be given. It also reads the whole volume, as
/// the mount does, so a volume the mount would refuse as damaged is refused here, with the same
/// words. The options matter: a volume whose only fault is clusters that files own and the bitmap
/// calls free is refused without a repair journal and accepted with one.
///
/// # Errors
///
/// The reason the volume is refused, as [`mount_writable`] gives it.
pub fn write_check_with(source: Arc<dyn BlockSource>, opts: WriteOptions) -> Result<()> {
    open_checked(Arc::new(ReadOnlyView(source)), opts)?.examine()
}

/// The clusters of the heap that the byte `range` touches. A range that touches the boot region, the
/// FAT or runs past the heap is refused: the writer cannot keep a write out of it.
fn reserved_clusters(geo: &Geometry, range: &Range<u64>) -> Result<Vec<u32>> {
    if range.is_empty() {
        return Ok(Vec::new());
    }
    let heap_end = u64::from(geo.cluster_count)
        .checked_mul(u64::from(geo.cluster_size))
        .and_then(|n| n.checked_add(geo.heap_offset))
        .ok_or_else(|| refuse("the volume's heap does not fit"))?;
    if range.start < geo.heap_offset || range.end > heap_end {
        return Err(refuse(
            "BitLocker's reserved space is outside the file system's cluster heap",
        ));
    }
    let size = u64::from(geo.cluster_size).max(1);
    let first = range
        .start
        .saturating_sub(geo.heap_offset)
        .checked_div(size)
        .unwrap_or(0);
    let last = range
        .end
        .saturating_sub(1)
        .saturating_sub(geo.heap_offset)
        .checked_div(size)
        .unwrap_or(0);
    (first..=last)
        .map(|n| {
            u32::try_from(n)
                .ok()
                .and_then(|n| n.checked_add(2))
                .ok_or_else(|| refuse("BitLocker's reserved space is outside the cluster heap"))
        })
        .collect()
}

/// Everything [`mount_writable`] does before it marks the volume dirty.
fn open_checked(target: Arc<dyn BlockTarget>, opts: WriteOptions) -> Result<ExFatWrite> {
    let source: Arc<dyn BlockSource> = target.clone();
    let reader = crate::mount(Arc::clone(&source))?;
    let geo = reader.geometry().clone();
    // The states that refuse a write mount are decided in `health`, which the volume's own
    // `health()` reads too.
    if let Some(first) = health::refusals(&geo, source.len()).first() {
        return Err(refuse(first.reason));
    }
    let table = Arc::clone(reader.fat_table());
    let root = reader.root_chain()?;
    let scan = usize::try_from(root.len().min(ROOT_SCAN)).unwrap_or(0);
    let mut head = vec![0u8; scan];
    root.read_at(0, &mut head)?;
    let (bm_first, bm_len) = find_bitmap(&head).ok_or_else(|| {
        corrupt(
            "exFAT root folder",
            CorruptKind::Other("no allocation bitmap entry"),
        )
    })?;
    let (sum, up_first, up_len) = find_upcase(&head).ok_or_else(|| {
        corrupt(
            "exFAT root folder",
            CorruptKind::Other("no up-case table entry"),
        )
    })?;
    let upcase = load_upcase(&geo, &table, &source, sum, up_first, up_len)?;
    let bitmap = Bitmap::load(&source, &geo, &table, bm_first, bm_len)?;
    let mut reserved = Vec::new();
    for range in &opts.reserved {
        for c in reserved_clusters(&geo, range)? {
            if bitmap.is_free_run(c, 1) {
                return Err(refuse(
                    "BitLocker's reserved space is not marked used in the file system, so writing could overwrite it",
                ));
            }
            reserved.push(c);
        }
    }
    let label = format!("exfat-{:08X}", geo.serial);
    let used = bitmap.used();
    let writer = ExFatWrite {
        reader,
        target,
        geo,
        table,
        opts,
        upcase,
        reserved,
        label,
        state: Mutex::new(State {
            dirs: HashMap::new(),
            owners: HashMap::new(),
            shapes: HashMap::new(),
            parents: HashMap::new(),
            bitmap,
            hint: 2,
            used,
            closed: false,
            repair: None,
        }),
    };
    Ok(writer)
}

/// The clusters of `sorted` (ascending) as `(first, count)` runs.
fn cluster_runs(sorted: &[u32]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for &c in sorted {
        match out.last_mut() {
            Some((first, n)) if first.checked_add(*n) == Some(c) => *n = n.saturating_add(1),
            _ => out.push((c, 1)),
        }
    }
    out
}

/// Reads the up-case table and checks its checksum.
fn load_upcase(
    geo: &Geometry,
    table: &Arc<ExTable>,
    source: &Arc<dyn BlockSource>,
    checksum: u32,
    first: u32,
    len: u64,
) -> Result<Upcase> {
    let bad = |what: &'static str| corrupt("exFAT up-case table", CorruptKind::Other(what));
    if len == 0 || len > upcase::MAX_TABLE_BYTES || !len.is_multiple_of(2) {
        return Err(bad("the table has an impossible length"));
    }
    let clusters = len.div_ceil(u64::from(geo.cluster_size));
    let chain =
        crate::table::follow(geo, table, Arc::clone(source), first, clusters)?.with_size(len);
    let mut bytes = vec![0u8; usize::try_from(len).unwrap_or(0)];
    if chain.broken().is_some() || chain.len() < len {
        // Allocated as one run without FAT entries.
        let at = geo
            .cluster_offset(first)
            .ok_or_else(|| bad("the table starts outside the heap"))?;
        source.read_at(at, &mut bytes)?;
    } else {
        chain.read_at(0, &mut bytes)?;
    }
    if table_checksum(&bytes) != checksum {
        return Err(refuse(
            "the up-case table's checksum is wrong: run Windows' disk check on the volume first",
        ));
    }
    Upcase::parse(&bytes).ok_or_else(|| bad("the table maps more than 65 536 units"))
}

impl ExFatWrite {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn cluster_size(&self) -> u64 {
        u64::from(self.geo.cluster_size)
    }

    fn cluster_bytes(&self) -> usize {
        usize::try_from(self.geo.cluster_size).unwrap_or(0)
    }

    fn sector_slots(&self) -> usize {
        usize::try_from(self.geo.bytes_per_sector)
            .unwrap_or(512)
            .checked_div(SLOT)
            .unwrap_or(16)
    }

    fn cluster_slots(&self) -> usize {
        self.cluster_bytes().checked_div(SLOT).unwrap_or(0)
    }

    fn root_key(&self) -> u32 {
        self.geo.root_cluster
    }

    fn write(&self, at: u64, bytes: &[u8]) -> Result<()> {
        self.target.write_at(at, bytes)
    }

    fn offset_of(&self, cluster: u32) -> Result<u64> {
        self.geo.cluster_offset(cluster).ok_or_else(|| {
            corrupt(
                "cluster chain",
                CorruptKind::Other("a cluster outside the volume"),
            )
        })
    }

    /// Writes the changed FAT spans.
    fn edit_fat(&self, edits: &[(u32, u32)]) -> Result<()> {
        for (pos, bytes) in self.table.apply(edits) {
            self.write(self.table.offset().saturating_add(pos), &bytes)?;
        }
        Ok(())
    }

    fn persist_bitmap(&self, pieces: Vec<(u64, Vec<u8>)>) -> Result<()> {
        for (at, bytes) in pieces {
            self.write(at, &bytes)?;
        }
        Ok(())
    }

    /// Sets or clears `VolumeDirty`.
    fn set_dirty(&self, dirty: bool) -> Result<()> {
        let mut b = [0u8; 2];
        self.target.read_at(VOLUME_FLAGS_AT, &mut b)?;
        let flags = u16::from_le_bytes(b);
        let new = if dirty {
            flags | FLAG_VOLUME_DIRTY
        } else {
            flags & !FLAG_VOLUME_DIRTY
        };
        if new != flags {
            self.write(VOLUME_FLAGS_AT, &new.to_le_bytes())?;
        }
        Ok(())
    }

    /// Before every change. A write after [`FileSystemWrite::close`] (the app closes a volume
    /// that has been quiet for a while and keeps writing on) sets `VolumeDirty` again, as the
    /// mount does; the first change repairs what the mount found.
    fn begin_write(&self, st: &mut State) -> Result<()> {
        if st.closed {
            self.set_dirty(true)?;
            st.closed = false;
        }
        if let Some(found) = st.repair.take() {
            self.repair(st, found)?;
        }
        Ok(())
    }

    // ---- check and repair ----

    /// Reads the whole volume before the mount writes anything: damage refuses it, and what may
    /// be repaired is remembered.
    fn examine(&self) -> Result<()> {
        let source: Arc<dyn BlockSource> = self.target.clone();
        let found = check::inspect(source, false, &self.reserved)?;
        // Owned but free in the bitmap is put right by the first write, so only with a journal,
        // and only when every such cluster is listed.
        let damage = found.other_damage.clone().or_else(|| {
            let beyond = found.unmarked_count > found.unmarked.len() as u64;
            (found.unmarked_count > 0 && (self.opts.repair.is_none() || beyond)).then(|| {
                format!(
                    "{} clusters that files own are free in the allocation bitmap",
                    found.unmarked_count
                )
            })
        });
        if let Some(damage) = damage {
            return Err(Error::ReadOnly {
                reason: format!(
                    "the volume is damaged ({damage}): run Windows' disk check on it first"
                )
                .into(),
            });
        }
        let faults =
            !(found.lost.is_empty() && found.stale.is_empty() && found.unmarked.is_empty());
        if self.opts.repair.is_some() && faults {
            self.lock().repair = Some(found);
        }
        Ok(())
    }

    /// The bytes on the volume that writing `pieces` of the bitmap and `spans` of the FAT
    /// changes.
    fn old_bytes(&self, pieces: &[(u64, Vec<u8>)], spans: &[(u64, Vec<u8>)]) -> Result<Vec<Saved>> {
        let bitmap = pieces.iter().map(|(at, new)| (*at, new.len()));
        let fat = spans
            .iter()
            .map(|(pos, new)| (self.table.offset().saturating_add(*pos), new.len()));
        bitmap
            .chain(fat)
            .map(|(offset, len)| {
                let mut bytes = vec![0u8; len];
                self.target.read_at(offset, &mut bytes)?;
                Ok(Saved { offset, bytes })
            })
            .collect()
    }

    /// Puts right what the mount's check found, after the journal has the bytes this changes.
    /// Every way out says what happened. Fails, changing nothing, when clusters that files own
    /// are free in the bitmap and the old bytes cannot be kept: writing on would hand them out.
    fn repair(&self, st: &mut State, found: check::Inspection) -> Result<()> {
        let Some(journal) = self.opts.repair.clone() else {
            return Ok(());
        };
        let note = |line: &str| journal.note(&self.label, line);
        // Freeing on an unsure walk could free a file; marking what is owned only takes space.
        let (lost, stale): (&[u32], &[u32]) = if found.unsure {
            (&[], &[])
        } else {
            (&found.lost, &found.stale)
        };
        if found.unsure && !(found.lost.is_empty() && found.stale.is_empty()) {
            note("clusters that look lost were left: the check may have missed a file");
        }
        if lost.is_empty() && stale.is_empty() && found.unmarked.is_empty() {
            return Ok(());
        }
        let undo = stale
            .iter()
            .map(|&c| Ok((c, self.table.entry(c)?)))
            .collect::<Result<Vec<_>>>()?;
        let freed = cluster_runs(lost);
        let marked = cluster_runs(&found.unmarked);
        for &(first, n) in &marked {
            st.bitmap.set(first, n, true);
        }
        for &(first, n) in &freed {
            st.bitmap.set(first, n, false);
        }
        let mut pieces = st.bitmap.pieces_of(&marked);
        pieces.extend(st.bitmap.pieces_of(&freed));
        let zeroed: Vec<(u32, u32)> = stale.iter().map(|&c| (c, 0)).collect();
        let spans = self.table.apply(&zeroed);
        st.used = st.bitmap.used();
        let kept = self
            .old_bytes(&pieces, &spans)
            .and_then(|saved| journal.save(&self.label, &saved));
        if let Err(error) = kept {
            for &(first, n) in &marked {
                st.bitmap.set(first, n, false);
            }
            for &(first, n) in &freed {
                st.bitmap.set(first, n, true);
            }
            self.table.apply(&undo);
            st.used = st.bitmap.used();
            if found.unmarked.is_empty() {
                note(&format!(
                    "repair skipped, the old bytes could not be kept: {error}"
                ));
                return Ok(());
            }
            let reason = format!(
                "clusters that files own are free in the bitmap and the old bytes could not be kept: {error}"
            );
            note(&format!("write refused: {reason}"));
            st.repair = Some(found);
            return Err(Error::ReadOnly {
                reason: reason.into(),
            });
        }
        let done: Vec<String> = [
            (lost.len(), "lost clusters freed"),
            (stale.len(), "stale FAT entries zeroed"),
            (found.unmarked.len(), "clusters that files own marked used"),
        ]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
        self.persist_bitmap(pieces)?;
        for (pos, bytes) in &spans {
            self.write(self.table.offset().saturating_add(*pos), bytes)?;
        }
        self.target.flush()?;
        note(&done.join(", "));
        Ok(())
    }

    // ---- folders ----

    /// The clusters of a chain that starts at `first`: `count` of them when
    /// the length is known, else up to the end of the chain.
    fn cluster_list(&self, first: u32, contiguous: bool, count: Option<u64>) -> Result<Vec<u32>> {
        let most = MAX_BYTES
            .checked_div(self.cluster_size())
            .unwrap_or(0)
            .saturating_add(1);
        if let Some(n) = count
            && n > most
        {
            return Err(Error::unsupported("a folder over 256 MiB"));
        }
        let mut out: Vec<u32> = Vec::new();
        if contiguous {
            let n = count.unwrap_or(1);
            for i in 0..n {
                let c = u64::from(first).saturating_add(i);
                let c = u32::try_from(c)
                    .ok()
                    .filter(|&c| c <= self.geo.last_cluster());
                out.push(c.ok_or_else(|| {
                    corrupt(
                        "cluster chain",
                        CorruptKind::Other("a contiguous run past the volume"),
                    )
                })?);
            }
            return Ok(out);
        }
        let mut cur = first;
        loop {
            out.push(cur);
            if count.is_some_and(|n| out.len() as u64 >= n) {
                return Ok(out);
            }
            if out.len() as u64 > most {
                return Err(Error::unsupported("a folder over 256 MiB"));
            }
            match self.table.next(cur)? {
                Next::Data(n) => cur = n,
                Next::End if count.is_none() => return Ok(out),
                _ => {
                    return Err(corrupt(
                        "cluster chain",
                        CorruptKind::Other("a chain runs into a free, bad or invalid cluster"),
                    ));
                }
            }
        }
    }

    fn load_dir(&self, st: &mut State, key: u32) -> Result<()> {
        if st.dirs.contains_key(&key) {
            return Ok(());
        }
        let (contiguous, clusters) = if key == self.root_key() {
            (false, self.cluster_list(key, false, None)?)
        } else {
            let shape = st.shapes.get(&key).copied().ok_or(Error::NotFound {
                node: u64::from(key),
            })?;
            let n = shape.len.div_ceil(self.cluster_size()).max(1);
            (
                shape.contiguous,
                self.cluster_list(key, shape.contiguous, Some(n))?,
            )
        };
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for &c in &clusters {
            let disk = self.offset_of(c)?;
            match runs.last_mut() {
                Some((d, l)) if d.checked_add(*l) == Some(disk) => {
                    *l = l.saturating_add(self.cluster_size());
                }
                _ => runs.push((disk, self.cluster_size())),
            }
        }
        let total = runs.iter().fold(0u64, |sum, r| sum.saturating_add(r.1));
        let mut bytes = vec![0u8; usize::try_from(total).unwrap_or(0)];
        let mut at = 0usize;
        for &(disk, len) in &runs {
            let len = usize::try_from(len).unwrap_or(0);
            if let Some(dst) = bytes.get_mut(at..at.saturating_add(len)) {
                self.target.read_bulk(disk, dst)?;
            }
            at = at.saturating_add(len);
        }
        for &c in &clusters {
            st.owners.insert(c, key);
        }
        let dir = Dir::new(clusters, bytes, runs, contiguous, &self.upcase);
        // The folders this one lists, for the owner search and the cycle check.
        for item in dir.items.values() {
            if let Some(head) = dir.slots(item.first, 2) {
                let (p, s) = head.split_at(SLOT);
                if let Some(m) = Meta::parse(p, s)
                    && m.is_dir()
                    && m.first_cluster >= 2
                {
                    st.parents.insert(m.first_cluster, key);
                    st.shapes.insert(
                        m.first_cluster,
                        Shape {
                            contiguous: m.contiguous(),
                            len: m.data_len,
                        },
                    );
                }
            }
        }
        st.dirs.insert(key, dir);
        Ok(())
    }

    /// Drops folders from memory beyond [`KEEP_DIRS`].
    fn trim(&self, st: &mut State) {
        if st.dirs.len() > KEEP_DIRS.saturating_add(1) {
            let root = self.root_key();
            st.dirs.retain(|&k, _| k == root);
        }
    }

    fn folder_of(&self, st: &State, off: u64) -> Option<u32> {
        let rel = off.checked_sub(self.geo.heap_offset)?;
        let c = u32::try_from(rel.checked_div(self.cluster_size())?)
            .ok()?
            .checked_add(2)?;
        st.owners.get(&c).copied()
    }

    /// Loads folders from the root, until `done` says stop. A folder that was
    /// not loaded before and is not what the search wanted is dropped again.
    fn search(&self, st: &mut State, done: &dyn Fn(&State) -> bool) -> Result<()> {
        let mut queue = vec![self.root_key()];
        let mut seen: HashSet<u32> = HashSet::new();
        while let Some(key) = queue.pop() {
            if !seen.insert(key) || seen.len() > 1 << 20 {
                continue;
            }
            let was_loaded = st.dirs.contains_key(&key);
            self.load_dir(st, key)?;
            if let Some(dir) = st.dirs.get(&key) {
                for item in dir.items.values() {
                    if let Some(head) = dir.slots(item.first, 2) {
                        let (p, s) = head.split_at(SLOT);
                        if let Some(m) = Meta::parse(p, s)
                            && m.is_dir()
                            && m.first_cluster >= 2
                        {
                            queue.push(m.first_cluster);
                        }
                    }
                }
            }
            if done(st) {
                return Ok(());
            }
            if key != self.root_key() && !was_loaded {
                st.dirs.remove(&key);
            }
        }
        Ok(())
    }

    /// The key of the folder whose bytes hold the volume offset `off`; that
    /// folder is loaded.
    fn owner_of(&self, st: &mut State, off: u64) -> Result<u32> {
        if self.folder_of(st, off).is_none() {
            let cluster = off
                .checked_sub(self.geo.heap_offset)
                .and_then(|r| r.checked_div(self.cluster_size()))
                .and_then(|c| u32::try_from(c).ok())
                .and_then(|c| c.checked_add(2))
                .ok_or(Error::NotFound { node: off })?;
            self.search(st, &|s| s.owners.contains_key(&cluster))?;
        }
        let key = self
            .folder_of(st, off)
            .ok_or(Error::NotFound { node: off })?;
        self.load_dir(st, key)?;
        Ok(key)
    }

    /// The key of the folder `node`.
    fn dir_key(&self, st: &mut State, node: NodeId) -> Result<u32> {
        if node.0 == self.reader.root().0 {
            return Ok(self.root_key());
        }
        let m = self.reader.meta_at(node)?;
        if !m.is_dir() {
            return Err(Error::NotADirectory { node: node.0 });
        }
        if m.first_cluster < 2 {
            return Err(corrupt(
                "directory entry",
                CorruptKind::Other("a folder with no cluster"),
            ));
        }
        st.shapes.insert(
            m.first_cluster,
            Shape {
                contiguous: m.contiguous(),
                len: m.data_len,
            },
        );
        Ok(m.first_cluster)
    }

    /// Where the set of the folder `node` lies (its folder's key and first
    /// slot); `None` for the root.
    fn home_of(&self, st: &mut State, node: NodeId) -> Result<Option<(u32, usize)>> {
        if node.0 == self.reader.root().0 {
            return Ok(None);
        }
        let key = self.owner_of(st, node.0)?;
        let slot = st
            .dirs
            .get(&key)
            .and_then(|d| d.slot_at(node.0))
            .ok_or(Error::NotFound { node: node.0 })?;
        Ok(Some((key, slot)))
    }

    /// Where `node` lives: its folder's key, the first slot of its set, and
    /// what the set says.
    fn locate(&self, st: &mut State, node: NodeId) -> Result<(u32, usize, Meta)> {
        let meta = self.reader.meta_at(node)?;
        let key = self.owner_of(st, node.0)?;
        let dir = st.dirs.get(&key).ok_or(Error::NotFound { node: node.0 })?;
        let slot = dir
            .slot_at(node.0)
            .filter(|&s| dir.item_at(s).is_some())
            .ok_or(Error::NotFound { node: node.0 })?;
        Ok((key, slot, meta))
    }

    // ---- space ----

    /// Takes `n` free clusters as runs: one run when the volume has room for
    /// one (the file is then contiguous), else several, chained in the FAT.
    /// The bitmap (and the FAT) are written.
    fn alloc(&self, st: &mut State, n: u64) -> Result<Vec<(u32, u32)>> {
        if n == 0 {
            return Ok(Vec::new());
        }
        let free = u64::from(st.bitmap.clusters()).saturating_sub(st.used);
        let full = |free: u64| Error::NoSpace {
            needed: n.saturating_mul(self.cluster_size()),
            free: free.saturating_mul(self.cluster_size()),
            what: "volume full",
        };
        if n > free {
            return Err(full(free));
        }
        let want = u32::try_from(n).map_err(|_| full(free))?;
        let end = st.bitmap.clusters().saturating_add(2);
        let hint = st.hint.max(2);
        let whole = st
            .bitmap
            .find_run(want, hint, end)
            .or_else(|| st.bitmap.find_run(want, 2, hint.saturating_add(want)));
        let runs = match whole {
            Some(first) => vec![(first, want)],
            None => st.bitmap.free_runs(n, hint),
        };
        let got: u64 = runs.iter().map(|r| u64::from(r.1)).sum();
        if got < n {
            return Err(full(got));
        }
        self.mark(st, &runs, true)?;
        if runs.len() > 1 {
            self.chain(&runs)?;
        }
        if let Some(&(first, len)) = runs.last() {
            st.hint = first.saturating_add(len);
            if st.hint > self.geo.last_cluster() {
                st.hint = 2;
            }
        }
        Ok(runs)
    }

    /// Sets or clears the bitmap bits of `runs` and writes them.
    fn mark(&self, st: &mut State, runs: &[(u32, u32)], used: bool) -> Result<()> {
        for &(first, len) in runs {
            let pieces = st.bitmap.set(first, len, used);
            self.persist_bitmap(pieces)?;
            st.used = if used {
                st.used.saturating_add(u64::from(len))
            } else {
                st.used.saturating_sub(u64::from(len))
            };
        }
        Ok(())
    }

    /// Writes FAT entries linking `runs` in order into one chain.
    fn chain(&self, runs: &[(u32, u32)]) -> Result<()> {
        let mut edits: Vec<(u32, u32)> = Vec::new();
        let mut prev: Option<u32> = None;
        for &(first, len) in runs {
            for c in first..first.saturating_add(len) {
                if let Some(p) = prev {
                    edits.push((p, c));
                }
                prev = Some(c);
            }
        }
        if let Some(p) = prev {
            edits.push((p, EOC));
        }
        self.edit_fat(&edits)
    }

    /// The clusters a set says it has, as runs, and whether they are chained
    /// in the FAT.
    fn runs_of(&self, m: &Meta) -> Result<(Vec<(u32, u32)>, bool)> {
        let n = m.data_len.div_ceil(self.cluster_size());
        if n == 0 || m.first_cluster < 2 {
            return Ok((Vec::new(), false));
        }
        if m.contiguous() {
            let len = u32::try_from(n)
                .ok()
                .filter(|&l| {
                    m.first_cluster
                        .checked_add(l)
                        .is_some_and(|e| e <= self.geo.last_cluster().saturating_add(1))
                })
                .ok_or_else(|| {
                    corrupt("exFAT file", CorruptKind::Other("a run past the volume"))
                })?;
            return Ok((vec![(m.first_cluster, len)], false));
        }
        let list = self.cluster_list(m.first_cluster, false, Some(n))?;
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for c in list {
            match runs.last_mut() {
                Some(last) if last.0.saturating_add(last.1) == c => {
                    last.1 = last.1.saturating_add(1);
                }
                _ => runs.push((c, 1)),
            }
        }
        Ok((runs, true))
    }

    /// Gives back clusters: their FAT entries first (when chained), then the
    /// bitmap.
    fn release(&self, st: &mut State, runs: &[(u32, u32)], chained: bool) -> Result<()> {
        if chained {
            let mut edits: Vec<(u32, u32)> = Vec::new();
            for &(first, len) in runs {
                for c in first..first.saturating_add(len) {
                    edits.push((c, 0));
                }
            }
            self.edit_fat(&edits)?;
        }
        self.mark(st, runs, false)?;
        if let Some(&(first, _)) = runs.first() {
            st.hint = st.hint.min(first).max(2);
        }
        Ok(())
    }

    /// Streams `len` bytes from `data` into `runs` (zero-padded to the end of
    /// the last cluster).
    fn write_data(
        &self,
        runs: &[(u32, u32)],
        data: &mut dyn std::io::Read,
        len: u64,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<()> {
        let cs = self.cluster_bytes().max(1);
        let piece = (CHUNK.checked_div(cs).unwrap_or(1).max(1)).saturating_mul(cs);
        let mut buf = vec![0u8; piece];
        let mut done = 0u64;
        for &(first, count) in runs {
            let base = self.offset_of(first)?;
            let total = u64::from(count).saturating_mul(self.cluster_size());
            let mut pos = 0u64;
            while pos < total {
                let span = total.saturating_sub(pos).min(piece as u64);
                let want = span.min(len.saturating_sub(done));
                let n = usize::try_from(span).unwrap_or(0);
                let out = buf.get_mut(..n).unwrap_or(&mut []);
                let take = usize::try_from(want).unwrap_or(0).min(out.len());
                let (filled, zero) = out.split_at_mut(take);
                data.read_exact(filled).map_err(|e| {
                    Error::io(
                        IoContext::Read {
                            offset: done,
                            len: want,
                        },
                        e,
                    )
                })?;
                zero.fill(0);
                self.write(base.saturating_add(pos), out)?;
                done = done.saturating_add(want);
                pos = pos.saturating_add(span);
                if progress(done).is_break() {
                    return Err(Error::Cancelled);
                }
            }
        }
        Ok(())
    }

    // ---- entry sets ----

    fn now(&self) -> Timestamp {
        Timestamp::from_system_time(std::time::SystemTime::now())
    }

    fn stamp(&self, t: Option<Timestamp>) -> Stamp {
        stamp_of(t.unwrap_or_else(|| self.now()), self.opts.utc_offset_secs)
    }

    fn name_hash(&self, units: &[u16]) -> u16 {
        self.upcase.hash(units)
    }

    /// Writes slots `first..first + count` of a folder to the volume, one
    /// sector at a time. The sector holding the primary entry goes last when
    /// `primary_last` (a set being made or changed), first when not (one being
    /// deleted).
    fn write_set(&self, dir: &Dir, first: usize, count: usize, primary_last: bool) -> Result<()> {
        let sector = usize::try_from(self.geo.bytes_per_sector)
            .unwrap_or(512)
            .max(SLOT);
        let start = first.saturating_mul(SLOT);
        let end = first.saturating_add(count).saturating_mul(SLOT);
        let mut chunks: Vec<(usize, usize)> = Vec::new();
        let mut at = start;
        while at < end {
            let next = (at.checked_div(sector).unwrap_or(0).saturating_add(1))
                .saturating_mul(sector)
                .min(end);
            chunks.push((at, next));
            at = next;
        }
        if primary_last {
            chunks.rotate_left(1);
        }
        for (a, b) in chunks {
            for (disk, range) in dir.pieces(a, b.saturating_sub(a)) {
                self.write(disk, dir.bytes.get(range).unwrap_or(&[]))?;
            }
        }
        Ok(())
    }

    /// Rewrites the set at `first` after `f` changed its bytes, with the
    /// checksum made right. Everything but what `f` touches (vendor entries
    /// included) is kept.
    ///
    /// Only the slots that changed are written, and only when they lie in
    /// one sector, so that one write makes the whole change or none of it (a
    /// set with a wrong checksum is deleted by a checker). `f` changes the
    /// primary entry (attributes, times) and the stream entry (length, first
    /// cluster), which are neighbours: they share a sector unless the primary
    /// is the last slot of one. Another writer's set may run across sectors
    /// in its name entries, which an edit does not touch. When the changed
    /// slots do span two sectors the edit is refused and nothing is written.
    fn edit_set(
        &self,
        st: &mut State,
        key: u32,
        first: usize,
        f: &mut dyn FnMut(&mut Vec<u8>),
    ) -> Result<()> {
        let sector_slots = self.sector_slots().max(1);
        let dir = st.dirs.get_mut(&key).ok_or(Error::NotFound {
            node: u64::from(key),
        })?;
        let count = dir
            .item_at(first)
            .map(|i| i.count)
            .ok_or(Error::NotFound { node: 0 })?;
        let old = dir
            .slots(first, count)
            .ok_or(Error::NotFound { node: 0 })?
            .to_vec();
        let mut set = old.clone();
        f(&mut set);
        let sum = set_checksum(&set);
        if let Some(dst) = set.get_mut(2..4) {
            dst.copy_from_slice(&sum.to_le_bytes());
        }
        let changed: Vec<usize> = (0..count)
            .filter(|&i| {
                let r = i.saturating_mul(SLOT)..i.saturating_add(1).saturating_mul(SLOT);
                old.get(r.clone()) != set.get(r)
            })
            .collect();
        let (Some(&lo), Some(&hi)) = (changed.first(), changed.last()) else {
            return Ok(());
        };
        let (lo, hi) = (first.saturating_add(lo), first.saturating_add(hi));
        if lo.checked_div(sector_slots) != hi.checked_div(sector_slots) {
            return Err(Error::unsupported(
                "changing an entry whose records straddle a sector boundary (copy it to a new name instead)",
            ));
        }
        dir.put(first, &set);
        for (disk, range) in dir.pieces(
            lo.saturating_mul(SLOT),
            hi.saturating_sub(lo).saturating_add(1).saturating_mul(SLOT),
        ) {
            self.write(disk, dir.bytes.get(range).unwrap_or(&[]))?;
        }
        Ok(())
    }

    /// Where the folder `key` has its own set: its folder's key and the first slot of the set; `None` for the root.
    fn home_of_key(&self, st: &mut State, key: u32) -> Result<Option<(u32, usize)>> {
        if key == self.root_key() {
            return Ok(None);
        }
        let parent = *st.parents.get(&key).ok_or(Error::NotFound {
            node: u64::from(key),
        })?;
        self.load_dir(st, parent)?;
        let pdir = st.dirs.get(&parent).ok_or(Error::NotFound {
            node: u64::from(parent),
        })?;
        for item in pdir.items.values() {
            if let Some(head) = pdir.slots(item.first, 2) {
                let (p, s) = head.split_at(SLOT);
                if Meta::parse(p, s).is_some_and(|m| m.is_dir() && m.first_cluster == key) {
                    return Ok(Some((parent, item.first)));
                }
            }
        }
        Err(Error::NotFound {
            node: u64::from(key),
        })
    }

    /// Like [`Self::edit_set`] for a set that cannot be changed in one sector write: the changed set is written
    /// as a new one in the same folder under the same name, then the old one is marked deleted. A cut between
    /// the two leaves both (the same name twice, the old one still whole); the repair removes the later.
    fn relocate_set(
        &self,
        st: &mut State,
        key: u32,
        first: usize,
        f: &mut dyn FnMut(&mut Vec<u8>),
    ) -> Result<()> {
        let (mut set, units) = {
            let dir = st.dirs.get(&key).ok_or(Error::NotFound {
                node: u64::from(key),
            })?;
            let (units, count) = dir.set_name(first).ok_or(Error::NotFound { node: 0 })?;
            let set = dir
                .slots(first, count)
                .ok_or(Error::NotFound { node: 0 })?
                .to_vec();
            (set, units)
        };
        f(&mut set);
        let sum = set_checksum(&set);
        if let Some(dst) = set.get_mut(2..4) {
            dst.copy_from_slice(&sum.to_le_bytes());
        }
        let home = self.home_of_key(st, key)?;
        let name_key = self.upcase.key(&units);
        self.add_set(st, key, home, name_key, &set)?;
        self.delete_set(st, key, first)
    }

    /// Marks the set at `first` deleted: the in-use bits cleared, the primary
    /// first.
    fn delete_set(&self, st: &mut State, key: u32, first: usize) -> Result<()> {
        let dir = st.dirs.get_mut(&key).ok_or(Error::NotFound {
            node: u64::from(key),
        })?;
        let count = dir
            .item_at(first)
            .map(|i| i.count)
            .ok_or(Error::NotFound { node: 0 })?;
        for s in first..first.saturating_add(count) {
            if let Some(b) = dir.bytes.get_mut(s.saturating_mul(SLOT)) {
                *b &= 0x7F;
            }
        }
        self.write_set(dir, first, count, false)?;
        dir.remove_item(first);
        dir.holes = true;
        Ok(())
    }

    /// Adds a folder cluster. `home` is where the folder's own set is (its
    /// length is updated there); `None` for the root.
    fn grow_dir(&self, st: &mut State, key: u32, home: Option<(u32, usize)>) -> Result<()> {
        let (last, contiguous, size, clusters) = {
            let dir = st.dirs.get(&key).ok_or(Error::NotFound {
                node: u64::from(key),
            })?;
            (
                dir.clusters.last().copied().ok_or_else(|| {
                    corrupt("folder", CorruptKind::Other("a folder with no clusters"))
                })?,
                dir.contiguous,
                dir.len(),
                dir.clusters.clone(),
            )
        };
        if size.saturating_add(self.cluster_size()) > MAX_BYTES {
            return Err(Error::NoSpace {
                needed: 1,
                free: 0,
                what: "folder full",
            });
        }
        if let Some((_, pfirst)) = home
            && pfirst.checked_rem(self.sector_slots().max(1))
                == Some(self.sector_slots().max(1).saturating_sub(1))
        {
            // The folder's own entry has its stream slot in the next sector:
            // its length could not change in one write.
            return Err(Error::unsupported(
                "growing a folder whose entry straddles a sector boundary (copy it to a new folder instead)",
            ));
        }
        let next = last.saturating_add(1);
        let adjacent = contiguous && home.is_some() && st.bitmap.is_free_run(next, 1);
        let new = if adjacent {
            self.mark(st, &[(next, 1)], true)?;
            next
        } else {
            self.alloc(st, 1)?
                .first()
                .map(|r| r.0)
                .ok_or(Error::NoSpace {
                    needed: self.cluster_size(),
                    free: 0,
                    what: "volume full",
                })?
        };
        let disk = self.offset_of(new)?;
        self.write(disk, &vec![0u8; self.cluster_bytes()])?;
        let mut still_contiguous = adjacent;
        if !adjacent {
            // The chain: the old clusters (a contiguous folder has no FAT
            // entries yet) linked to the new one, which ends it.
            let mut edits: Vec<(u32, u32)> = Vec::new();
            if contiguous {
                for pair in clusters.windows(2) {
                    if let [a, b] = pair {
                        edits.push((*a, *b));
                    }
                }
            }
            edits.push((last, new));
            edits.push((new, EOC));
            self.edit_fat(&edits)?;
            still_contiguous = false;
        }
        if let Some((pkey, pfirst)) = home {
            let new_len = size.saturating_add(self.cluster_size());
            let clear = contiguous && !still_contiguous;
            self.edit_set(st, pkey, pfirst, &mut |set: &mut Vec<u8>| {
                if let Some(stream) = set.get_mut(SLOT..2 * SLOT) {
                    if clear && let Some(f) = stream.get_mut(1) {
                        *f &= !FLAG_NO_FAT_CHAIN;
                    }
                    if let Some(d) = stream.get_mut(8..16) {
                        d.copy_from_slice(&new_len.to_le_bytes());
                    }
                    if let Some(d) = stream.get_mut(24..32) {
                        d.copy_from_slice(&new_len.to_le_bytes());
                    }
                }
            })?;
            st.shapes.insert(
                key,
                Shape {
                    contiguous: still_contiguous,
                    len: new_len,
                },
            );
        }
        st.owners.insert(new, key);
        if let Some(dir) = st.dirs.get_mut(&key) {
            dir.contiguous = still_contiguous;
            dir.extend(&[(new, disk)], self.cluster_size());
        }
        Ok(())
    }

    /// Puts a set into a folder and returns its first slot. A set is placed
    /// where one sector write makes it appear; the slots skipped to get there
    /// are marked unused first.
    fn add_set(
        &self,
        st: &mut State,
        key: u32,
        home: Option<(u32, usize)>,
        name_key: Vec<u16>,
        set: &[u8],
    ) -> Result<usize> {
        let n = set.len().checked_div(SLOT).unwrap_or(0);
        let start = loop {
            let dir = st.dirs.get(&key).ok_or(Error::NotFound {
                node: u64::from(key),
            })?;
            if let Some(s) = dir.find_room(n, self.sector_slots(), self.cluster_slots()) {
                break s;
            }
            self.grow_dir(st, key, home)?;
        };
        let dir = st.dirs.get_mut(&key).ok_or(Error::NotFound {
            node: u64::from(key),
        })?;
        if start > dir.end {
            // Unused slots up to the set, written before it.
            let from = dir.end;
            let pad = start.saturating_sub(from);
            let mut bytes = vec![0u8; pad.saturating_mul(SLOT)];
            for slot in bytes.chunks_mut(SLOT) {
                if let Some(b) = slot.first_mut() {
                    *b = 0x05;
                }
            }
            dir.put(from, &bytes);
            dir.holes = true;
            dir.end = start;
            self.write_set(dir, from, pad, false)?;
        }
        dir.put(start, set);
        self.write_set(dir, start, n, true)?;
        dir.add_item(name_key, start, n);
        Ok(start)
    }

    fn node_of(&self, dir: &Dir, slot: usize) -> Result<NodeId> {
        dir.slot_offset(slot)
            .map(NodeId)
            .ok_or_else(|| corrupt("folder", CorruptKind::Other("a slot outside the folder")))
    }

    /// Checks a name against the volume and a folder; gives the units and the
    /// key to index it by.
    fn plan(&self, dir: &Dir, name: &str, ignore: Option<usize>) -> Result<(Vec<u16>, Vec<u16>)> {
        let units = names::validate(name)?;
        if slots_for(units.len()) > self.cluster_slots() {
            return Err(Error::InvalidName {
                reason: "the name needs more directory entries than a cluster holds".into(),
            });
        }
        let key = self.upcase.key(&units);
        if let Some(hit) = dir.items.get(&key)
            && Some(hit.first) != ignore
        {
            return Err(Error::AlreadyExists {
                name: name.to_owned(),
            });
        }
        Ok((units, key))
    }

    fn fields(
        &self,
        attr: u16,
        (created, modified): (Stamp, Stamp),
        flags: u8,
        first: u32,
        len: u64,
    ) -> Fields {
        Fields {
            attr,
            created,
            modified,
            accessed: modified,
            flags,
            first,
            len,
        }
    }
}

/// The stream flags of a file in `runs`: contiguous when it is one run, and
/// "no FAT chain" is not said of an empty file (as `mkfs.exfat`'s driver does,
/// and `fsck.exfat` insists).
fn stream_flags(runs: &[(u32, u32)]) -> u8 {
    if runs.len() == 1 {
        FLAG_ALLOC | FLAG_NO_FAT_CHAIN
    } else {
        FLAG_ALLOC
    }
}

fn put_stamp(set: &mut [u8], at_time: usize, at_tenths: Option<usize>, at_offset: usize, s: Stamp) {
    if let Some(d) = set.get_mut(at_time..at_time.saturating_add(4)) {
        d.copy_from_slice(&s.packed.to_le_bytes());
    }
    if let Some(i) = at_tenths
        && let Some(b) = set.get_mut(i)
    {
        *b = s.tenths;
    }
    if let Some(b) = set.get_mut(at_offset) {
        *b = s.offset;
    }
}

/// The three times of a set's primary entry.
fn patch_times(
    set: &mut [u8],
    created: Option<Stamp>,
    modified: Option<Stamp>,
    accessed: Option<Stamp>,
) {
    if let Some(s) = created {
        put_stamp(set, 8, Some(20), 22, s);
    }
    if let Some(s) = modified {
        put_stamp(set, 12, Some(21), 23, s);
    }
    if let Some(s) = accessed {
        put_stamp(set, 16, None, 24, s);
    }
}

/// The name entries (the bytes after the stream slot) for `units`.
fn name_entries(units: &[u16]) -> Vec<u8> {
    let zero = Stamp {
        packed: 0,
        tenths: 0,
        offset: 0,
    };
    let f = Fields {
        attr: 0,
        created: zero,
        modified: zero,
        accessed: zero,
        flags: 0,
        first: 0,
        len: 0,
    };
    build_set(units, 0, &f)
        .get(2usize.saturating_mul(SLOT)..)
        .unwrap_or(&[])
        .to_vec()
}

impl FileSystem for ExFatWrite {
    fn identity(&self) -> Option<VolumeIdentity> {
        // Read through the reader, which sees the volume as the writes leave it; the dirty mark
        // is in the boot sector, which the marker does not cover.
        self.reader.identity()
    }
    fn volume_uuid(&self) -> Option<VolumeUuid> {
        self.reader.volume_uuid()
    }
    fn health(&self) -> VolumeHealth {
        // Mounted, so the volume's state passed the mount's decision; it is the writer's own now.
        VolumeHealth::clean()
    }
    fn capabilities(&self) -> Option<&'static Capabilities> {
        self.reader.capabilities()
    }
    fn info(&self) -> VolumeInfo {
        let mut info = self.reader.info();
        let st = self.lock();
        let free = u64::from(self.geo.cluster_count).saturating_sub(st.used);
        info.free_bytes = Some(free.saturating_mul(self.cluster_size()));
        info
    }
    fn root(&self) -> NodeId {
        self.reader.root()
    }
    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        self.reader.metadata(node)
    }
    fn lookup(&self, dir: NodeId, name: &str) -> Result<Option<NodeId>> {
        self.reader.lookup(dir, name)
    }
    fn read_dir(&self, dir: NodeId) -> Result<Box<dyn DirStream>> {
        self.reader.read_dir(dir)
    }
    fn extents(&self, node: NodeId, stream: Stream) -> Result<Vec<Extent>> {
        self.reader.extents(node, stream)
    }
    fn allocation_map(&self, buckets: usize) -> Result<AllocationMap> {
        self.reader.allocation_map(buckets)
    }
    fn open(&self, node: NodeId, stream: Stream) -> Result<Arc<dyn BlockSource>> {
        self.reader.open(node, stream)
    }
    fn writer(&self) -> Option<&dyn FileSystemWrite> {
        Some(self)
    }
}

fn no(reason: &'static str) -> Allowed {
    Allowed::No(reason.into())
}

impl FileSystemWrite for ExFatWrite {
    fn write_support(&self, node: NodeId) -> WriteSupport {
        let mut s = WriteSupport::all();
        if node.0 == self.reader.root().0 {
            s.rename = no("the root folder cannot be renamed");
            s.remove = no("the root folder cannot be removed");
            s.overwrite = no("a folder has no data to replace");
            return s;
        }
        match self.reader.meta_at(node) {
            Ok(m) if m.is_dir() => s.overwrite = no("a folder has no data to replace"),
            Ok(_) => s.create = no("a file cannot hold files"),
            Err(_) => return WriteSupport::none("not an item of this volume"),
        }
        s
    }

    fn create_dir(&self, parent: NodeId, name: &str, times: &NewTimes) -> Result<NodeId> {
        let mut st = self.lock();
        self.begin_write(&mut st)?;
        let st = &mut *st;
        let pkey = self.dir_key(st, parent)?;
        self.load_dir(st, pkey)?;
        let home = self.home_of(st, parent)?;
        let (units, key) = {
            let dir = st
                .dirs
                .get(&pkey)
                .ok_or(Error::NotFound { node: parent.0 })?;
            self.plan(dir, name, None)?
        };
        let stamps = (
            self.stamp(times.created),
            self.stamp(times.modified.or(times.created)),
        );
        let runs = self.alloc(st, 1)?;
        let cluster = runs.first().map(|r| r.0).ok_or(Error::NoSpace {
            needed: self.cluster_size(),
            free: 0,
            what: "volume full",
        })?;
        let result = (|| {
            self.write(self.offset_of(cluster)?, &vec![0u8; self.cluster_bytes()])?;
            let f = self.fields(
                ATTR_DIRECTORY,
                stamps,
                FLAG_ALLOC | FLAG_NO_FAT_CHAIN,
                cluster,
                self.cluster_size(),
            );
            let set = build_set(&units, self.name_hash(&units), &f);
            self.add_set(st, pkey, home, key, &set)
        })();
        let slot = match result {
            Ok(s) => s,
            Err(e) => {
                let _ = self.release(st, &runs, false);
                return Err(e);
            }
        };
        let node = self.node_of(st.dirs.get(&pkey).ok_or(Error::NotFound { node: 0 })?, slot)?;
        st.owners.insert(cluster, cluster);
        st.parents.insert(cluster, pkey);
        st.shapes.insert(
            cluster,
            Shape {
                contiguous: true,
                len: self.cluster_size(),
            },
        );
        self.trim(st);
        Ok(node)
    }

    fn create_file(
        &self,
        parent: NodeId,
        name: &str,
        data: &mut dyn std::io::Read,
        len: u64,
        times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<NodeId> {
        let mut st = self.lock();
        self.begin_write(&mut st)?;
        let st = &mut *st;
        let pkey = self.dir_key(st, parent)?;
        self.load_dir(st, pkey)?;
        let home = self.home_of(st, parent)?;
        let (units, key) = {
            let dir = st
                .dirs
                .get(&pkey)
                .ok_or(Error::NotFound { node: parent.0 })?;
            self.plan(dir, name, None)?
        };
        let stamps = (
            self.stamp(times.created),
            self.stamp(times.modified.or(times.created)),
        );
        let runs = self.alloc(st, len.div_ceil(self.cluster_size()))?;
        let first = runs.first().map_or(0, |r| r.0);
        let chained = runs.len() > 1;
        let flags = stream_flags(&runs);
        let result = (|| {
            self.write_data(&runs, data, len, progress)?;
            let f = self.fields(ATTR_ARCHIVE, stamps, flags, first, len);
            let set = build_set(&units, self.name_hash(&units), &f);
            self.add_set(st, pkey, home, key, &set)
        })();
        let slot = match result {
            Ok(s) => s,
            Err(e) => {
                let _ = self.release(st, &runs, chained);
                return Err(e);
            }
        };
        let node = self.node_of(st.dirs.get(&pkey).ok_or(Error::NotFound { node: 0 })?, slot)?;
        self.trim(st);
        Ok(node)
    }

    fn overwrite(
        &self,
        node: NodeId,
        data: &mut dyn std::io::Read,
        len: u64,
        times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<()> {
        let mut st = self.lock();
        self.begin_write(&mut st)?;
        let st = &mut *st;
        let (key, slot, meta) = self.locate(st, node)?;
        if meta.is_dir() {
            return Err(Error::IsADirectory { node: node.0 });
        }
        // A new length and first cluster change the primary and the stream slots, which must be one sector write.
        // When the primary is the last slot of its sector (Windows does not align its sets: about 1 in 8 files) the
        // set is written anew elsewhere in the folder and the old one deleted after, as a move does: the file then
        // has a new node id.
        let per_sector = self.sector_slots().max(1);
        let relocate = slot.checked_rem(per_sector) == per_sector.checked_sub(1);
        let (old_runs, old_chained) = self.runs_of(&meta)?;
        let runs = self.alloc(st, len.div_ceil(self.cluster_size()))?;
        let first = runs.first().map_or(0, |r| r.0);
        let chained = runs.len() > 1;
        let flags = stream_flags(&runs);
        let modified = self.stamp(times.modified);
        let result = (|| {
            self.write_data(&runs, data, len, progress)?;
            let mut patch = |set: &mut Vec<u8>| {
                if let Some(a) = set.get_mut(4..6) {
                    let attr = u16::from_le_bytes([
                        a.first().copied().unwrap_or(0),
                        a.get(1).copied().unwrap_or(0),
                    ]);
                    a.copy_from_slice(&(attr | ATTR_ARCHIVE).to_le_bytes());
                }
                patch_times(set, None, Some(modified), Some(modified));
                if let Some(stream) = set.get_mut(SLOT..2 * SLOT) {
                    if let Some(f) = stream.get_mut(1) {
                        *f = flags;
                    }
                    if let Some(d) = stream.get_mut(8..16) {
                        d.copy_from_slice(&len.to_le_bytes());
                    }
                    if let Some(d) = stream.get_mut(20..24) {
                        d.copy_from_slice(&first.to_le_bytes());
                    }
                    if let Some(d) = stream.get_mut(24..32) {
                        d.copy_from_slice(&len.to_le_bytes());
                    }
                }
            };
            if relocate {
                self.relocate_set(st, key, slot, &mut patch)
            } else {
                self.edit_set(st, key, slot, &mut patch)
            }
        })();
        if let Err(e) = result {
            let _ = self.release(st, &runs, chained);
            return Err(e);
        }
        self.release(st, &old_runs, old_chained)?;
        self.trim(st);
        Ok(())
    }

    fn rename(&self, node: NodeId, new_parent: NodeId, new_name: &str) -> Result<()> {
        let mut st = self.lock();
        self.begin_write(&mut st)?;
        let st = &mut *st;
        let (key, slot, meta) = self.locate(st, node)?;
        let nkey = self.dir_key(st, new_parent)?;
        self.load_dir(st, nkey)?;
        let home = self.home_of(st, new_parent)?;
        let same_dir = key == nkey;
        if meta.is_dir() && !same_dir {
            // Not into itself or below.
            let mut cur = nkey;
            for _ in 0..4096 {
                if cur == meta.first_cluster {
                    return Err(Error::InvalidName {
                        reason: "a folder cannot move into itself".into(),
                    });
                }
                if cur == self.root_key() {
                    break;
                }
                if !st.parents.contains_key(&cur) {
                    self.search(st, &|s| s.parents.contains_key(&cur))?;
                }
                let Some(&up) = st.parents.get(&cur) else {
                    return Err(Error::NotFound {
                        node: u64::from(cur),
                    });
                };
                cur = up;
            }
        }
        let (units, name_key) = {
            let dir = st
                .dirs
                .get(&nkey)
                .ok_or(Error::NotFound { node: new_parent.0 })?;
            self.plan(dir, new_name, if same_dir { Some(slot) } else { None })?
        };
        let old_set = {
            let dir = st.dirs.get(&key).ok_or(Error::NotFound { node: node.0 })?;
            let count = dir
                .item_at(slot)
                .map(|i| i.count)
                .ok_or(Error::NotFound { node: node.0 })?;
            dir.slots(slot, count)
                .ok_or(Error::NotFound { node: node.0 })?
                .to_vec()
        };
        let old_names =
            usize::from(old_set.get(SLOT + 3).copied().unwrap_or(0)).div_ceil(UNITS_PER_NAME);
        let extras = old_set
            .get(old_names.saturating_add(2).saturating_mul(SLOT)..)
            .unwrap_or(&[]);
        let mut set: Vec<u8> = old_set.get(..2 * SLOT).unwrap_or(&[]).to_vec();
        set.extend_from_slice(&name_entries(&units));
        set.extend_from_slice(extras);
        let total = set.len().checked_div(SLOT).unwrap_or(0);
        if let Some(b) = set.get_mut(1) {
            *b = u8::try_from(total.saturating_sub(1)).unwrap_or(0);
        }
        if let Some(b) = set.get_mut(SLOT + 3) {
            *b = u8::try_from(units.len()).unwrap_or(0);
        }
        if let Some(d) = set.get_mut(SLOT + 4..SLOT + 6) {
            d.copy_from_slice(&self.name_hash(&units).to_le_bytes());
        }
        let sum = set_checksum(&set);
        if let Some(d) = set.get_mut(2..4) {
            d.copy_from_slice(&sum.to_le_bytes());
        }
        let old_n = old_set.len().checked_div(SLOT).unwrap_or(0);
        let sector = self.sector_slots();
        let in_place = same_dir
            && total == old_n
            && slot.checked_div(sector)
                == slot
                    .saturating_add(total)
                    .saturating_sub(1)
                    .checked_div(sector);
        if in_place {
            let dir = st.dirs.get_mut(&key).ok_or(Error::NotFound { node: 0 })?;
            dir.put(slot, &set);
            self.write_set(dir, slot, total, true)?;
            dir.remove_item(slot);
            dir.add_item(name_key, slot, total);
            return Ok(());
        }
        // The new set first, the old one marked deleted after.
        self.add_set(st, nkey, home, name_key, &set)?;
        self.delete_set(st, key, slot)?;
        self.trim(st);
        Ok(())
    }

    fn remove(&self, node: NodeId) -> Result<()> {
        let mut st = self.lock();
        self.begin_write(&mut st)?;
        let st = &mut *st;
        if node.0 == self.reader.root().0 {
            return Err(Error::InvalidName {
                reason: "the root folder cannot be removed".into(),
            });
        }
        let (key, slot, meta) = self.locate(st, node)?;
        if meta.is_dir() {
            let own = meta.first_cluster;
            st.shapes.insert(
                own,
                Shape {
                    contiguous: meta.contiguous(),
                    len: meta.data_len,
                },
            );
            self.load_dir(st, own)?;
            if !st.dirs.get(&own).is_some_and(|d| d.items.is_empty()) {
                return Err(Error::NotEmpty);
            }
            if let Some(d) = st.dirs.remove(&own) {
                for c in d.clusters {
                    st.owners.remove(&c);
                }
            }
            st.shapes.remove(&own);
            st.parents.remove(&own);
        }
        let (runs, chained) = self.runs_of(&meta)?;
        self.delete_set(st, key, slot)?;
        self.release(st, &runs, chained)?;
        self.trim(st);
        Ok(())
    }

    fn check_name(&self, parent: NodeId, name: &str) -> Result<()> {
        let mut st = self.lock();
        let st = &mut *st;
        let key = self.dir_key(st, parent)?;
        self.load_dir(st, key)?;
        let dir = st
            .dirs
            .get(&key)
            .ok_or(Error::NotFound { node: parent.0 })?;
        self.plan(dir, name, None).map(|_| ())
    }

    fn set_times(&self, node: NodeId, times: &SetTimes) -> Result<()> {
        let mut st = self.lock();
        self.begin_write(&mut st)?;
        let st = &mut *st;
        let (key, slot, _) = self.locate(st, node)?;
        let off = self.opts.utc_offset_secs;
        let (c, m, a) = (
            times.created.map(|t| stamp_of(t, off)),
            times.modified.map(|t| stamp_of(t, off)),
            times.accessed.map(|t| stamp_of(t, off)),
        );
        self.edit_set(st, key, slot, &mut |set: &mut Vec<u8>| {
            patch_times(set, c, m, a);
        })
    }

    fn set_attributes(&self, node: NodeId, attributes: FileAttributes) -> Result<()> {
        let mut st = self.lock();
        self.begin_write(&mut st)?;
        let st = &mut *st;
        let (key, slot, meta) = self.locate(st, node)?;
        let mut attr = meta.attr & ATTR_DIRECTORY;
        for (flag, bit) in [
            (FileAttributes::READ_ONLY, ATTR_READ_ONLY),
            (FileAttributes::HIDDEN, ATTR_HIDDEN),
            (FileAttributes::SYSTEM, ATTR_SYSTEM),
            (FileAttributes::ARCHIVE, ATTR_ARCHIVE),
        ] {
            if attributes.has(flag) && !(meta.is_dir() && bit == ATTR_ARCHIVE) {
                attr |= bit;
            }
        }
        self.edit_set(st, key, slot, &mut |set: &mut Vec<u8>| {
            if let Some(a) = set.get_mut(4..6) {
                a.copy_from_slice(&attr.to_le_bytes());
            }
        })
    }

    fn check(&self) -> Result<CheckReport> {
        // Held so that no write moves the volume under the check.
        let st = self.lock();
        let source: Arc<dyn BlockSource> = self.target.clone();
        Ok(check::inspect(source, !st.closed, &self.reserved)?.report)
    }

    fn close(&self) -> Result<()> {
        let mut st = self.lock();
        if st.closed {
            return Ok(());
        }
        let total = u64::from(self.geo.cluster_count).max(1);
        let pct = u8::try_from(
            st.used
                .saturating_mul(100)
                .checked_div(total)
                .unwrap_or(0)
                .min(100),
        )
        .unwrap_or(0xFF);
        self.write(PERCENT_IN_USE_AT, &[pct])?;
        self.target.flush()?;
        self.set_dirty(false)?;
        self.target.flush()?;
        st.closed = true;
        Ok(())
    }
}

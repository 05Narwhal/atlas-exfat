// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Repair inside a write: what is freed, what is never touched, and what a cut leaves.

use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::fs::{CheckReport, FileSystem, NewTimes, Stream};
use atlas_fs_core::io::block::{BlockSource, BlockTarget, MemSource, MemTarget};
use atlas_fs_core::repair::{RepairJournal, Saved};
use atlas_fs_core::testkit::ops::{self, Data};
use atlas_fs_core::testkit::{CutMode, run_crash_cuts};

use super::bitmap::Bitmap;
use super::entries::set_checksum;
use super::{ExFatWrite, WriteOptions, mount_writable, small_table, table_checksum};
use crate::boot::{self, Geometry};
use crate::dir::find_bitmap;
use crate::table::ExTable;
use crate::test_volume::blank;

const SIZES: [(u32, u32); 2] = [(512, 6000), (4096, 2000)];
const KEPT: Data = Data { len: 9000, seed: 3 };
const NEW: Data = Data { len: 5000, seed: 8 };
const END: u32 = 0xFFFF_FFFF;
const BAD: u32 = 0xFFFF_FFF7;
/// The root of a blank volume: label, bitmap and up-case entries, then what is added.
const KEPT_SET: usize = 3 * 32;

#[derive(Debug, Default)]
struct Journal {
    saved: Mutex<Vec<Saved>>,
    notes: Mutex<Vec<String>>,
    full: bool,
}

impl Journal {
    fn full() -> Arc<Self> {
        Arc::new(Self {
            full: true,
            ..Self::default()
        })
    }

    fn notes(&self) -> Vec<String> {
        self.notes.lock().unwrap().clone()
    }

    fn saved(&self) -> Vec<Saved> {
        self.saved.lock().unwrap().clone()
    }
}

impl RepairJournal for Journal {
    fn save(&self, volume: &str, saved: &[Saved]) -> Result<()> {
        assert!(volume.starts_with("exfat-"), "{volume}");
        if self.full {
            return Err(Error::ReadOnly {
                reason: "the journal is full".into(),
            });
        }
        self.saved.lock().unwrap().extend_from_slice(saved);
        Ok(())
    }

    fn note(&self, _: &str, line: &str) {
        self.notes.lock().unwrap().push(line.to_owned());
    }
}

fn geometry(image: &[u8]) -> Geometry {
    boot::parse(&image[..512]).unwrap()
}

fn source(image: &[u8]) -> Arc<dyn BlockSource> {
    Arc::new(MemSource::new(image.to_vec()))
}

fn table(image: &[u8]) -> ExTable {
    ExTable::load(source(image), &geometry(image)).unwrap()
}

fn root_at(image: &[u8]) -> usize {
    let geo = geometry(image);
    usize::try_from(geo.cluster_offset(geo.root_cluster).unwrap()).unwrap()
}

fn set_fat(image: &mut [u8], edits: &[(u32, u32)]) {
    let geo = geometry(image);
    for (pos, bytes) in table(image).apply(edits) {
        let at = usize::try_from(geo.fat_offset + pos).unwrap();
        image[at..at + bytes.len()].copy_from_slice(&bytes);
    }
}

fn bitmap(image: &[u8]) -> Bitmap {
    let geo = geometry(image);
    let at = root_at(image);
    let (first, len) = find_bitmap(&image[at..at + 512]).unwrap();
    Bitmap::load(&source(image), &geo, &table(image), first, len).unwrap()
}

fn set_bits(image: &mut [u8], clusters: &[u32], used: bool) {
    let mut map = bitmap(image);
    for &c in clusters {
        for (at, bytes) in map.set(c, 1, used) {
            let at = usize::try_from(at).unwrap();
            image[at..at + bytes.len()].copy_from_slice(&bytes);
        }
    }
}

fn marked(image: &[u8], cluster: u32) -> bool {
    !bitmap(image).is_free_run(cluster, 1)
}

/// Marks `n` free clusters that nothing names as used, chains them, and returns them.
fn lose(image: &mut [u8], n: u64) -> Vec<u32> {
    let half = geometry(image).cluster_count / 2;
    let clusters: Vec<u32> = bitmap(image)
        .free_runs(n, half)
        .into_iter()
        .flat_map(|(c, len)| c..c + len)
        .collect();
    let mut edits: Vec<(u32, u32)> = clusters
        .iter()
        .zip(clusters.iter().skip(1))
        .map(|(&a, &b)| (a, b))
        .collect();
    edits.push((*clusters.last().unwrap(), END));
    set_fat(image, &edits);
    set_bits(image, &clusters, true);
    clusters
}

fn add(fs: &ExFatWrite, name: &str, data: &Data) -> Result<()> {
    fs.writer()
        .unwrap()
        .create_file(
            fs.root(),
            name,
            &mut data.reader(),
            data.len,
            &NewTimes::default(),
            &mut |_| ControlFlow::Continue(()),
        )
        .map(drop)
}

fn dir(fs: &ExFatWrite, name: &str) -> Result<()> {
    fs.writer()
        .unwrap()
        .create_dir(fs.root(), name, &NewTimes::default())
        .map(drop)
}

/// A clean volume with one file.
fn volume(cluster_bytes: u32, clusters: u32) -> Vec<u8> {
    let t = Arc::new(MemTarget::new(blank(cluster_bytes, clusters)));
    let fs = mount_writable(t.clone(), WriteOptions::default()).unwrap();
    add(&fs, "kept.bin", &KEPT).unwrap();
    fs.writer().unwrap().close().unwrap();
    t.snapshot()
}

/// The first cluster of the file added by [`volume`], whose clusters are contiguous.
fn kept_first(image: &[u8]) -> u32 {
    let stream = root_at(image) + KEPT_SET + 32;
    u32::from_le_bytes(image[stream + 20..stream + 24].try_into().unwrap())
}

/// Recomputes the checksum of the set at `at`.
fn reseal(image: &mut [u8], at: usize) {
    let len = 32 * (usize::from(image[at + 1]) + 1);
    let sum = set_checksum(&image[at..at + len]);
    image[at + 2..at + 4].copy_from_slice(&sum.to_le_bytes());
}

fn report(image: &[u8]) -> CheckReport {
    super::check(source(image)).unwrap()
}

fn content(image: &[u8], name: &str) -> Vec<u8> {
    let fs = crate::mount(source(image)).unwrap();
    let node = ops::find(&fs, name).unwrap();
    let s = fs.open(node, Stream::Data).unwrap();
    let mut b = vec![0u8; usize::try_from(s.len()).unwrap()];
    s.read_at(0, &mut b).unwrap();
    b
}

/// Mounts with `journal`, writes two files, closes; the image after.
fn write_with(image: &[u8], opts: WriteOptions, journal: &Arc<Journal>) -> Vec<u8> {
    let t = Arc::new(MemTarget::new(image.to_vec()));
    let fs = mount_writable(t.clone(), opts.with_repair(journal.clone())).unwrap();
    assert!(journal.saved().is_empty(), "nothing before a change");
    add(&fs, "new.bin", &NEW).unwrap();
    add(&fs, "more.bin", &NEW).unwrap();
    fs.writer().unwrap().close().unwrap();
    t.snapshot()
}

fn refused(image: &[u8], journal: Option<Arc<Journal>>) {
    let t = Arc::new(MemTarget::new(image.to_vec()));
    let mut opts = WriteOptions::default();
    if let Some(journal) = &journal {
        opts = opts.with_repair(journal.clone());
    }
    let error = mount_writable(t.clone(), opts).err().expect("refused");
    assert!(matches!(error, Error::ReadOnly { .. }), "{error}");
    assert!(error.to_string().contains("damaged"), "{error}");
    assert!(t.snapshot() == image, "a refused volume is not written");
    assert!(journal.is_none_or(|j| j.saved().is_empty()));
}

#[test]
fn lost_clusters_are_freed_at_the_first_write_with_the_old_bytes_kept() {
    for (cs, clusters) in SIZES {
        let mut image = volume(cs, clusters);
        let lost = lose(&mut image, 3);
        // A lost cluster that points into the kept file: only it is freed.
        let stray = lose(&mut image, 1)[0];
        let first = kept_first(&image);
        set_fat(&mut image, &[(stray, first)]);
        // One marked bad stays marked, or it would be handed out.
        let bad = lose(&mut image, 1)[0];
        set_fat(&mut image, &[(bad, BAD)]);
        assert!(report(&image).is_crash_safe(), "{cs}");
        assert!(!report(&image).is_clean(), "{cs}");

        let journal = Arc::new(Journal::default());
        let after = write_with(&image, WriteOptions::default(), &journal);
        assert!(report(&after).is_clean(), "{cs}: {:?}", report(&after));
        assert!(content(&after, "kept.bin") == KEPT.bytes(), "{cs}");
        assert!(content(&after, "new.bin") == NEW.bytes(), "{cs}");
        assert_eq!(
            journal.notes(),
            ["4 lost clusters freed, 4 stale FAT entries zeroed"],
            "{cs}"
        );
        // What was kept is what the volume held, so writing it back undoes the repair.
        let saved = journal.saved();
        assert!(!saved.is_empty());
        for s in &saved {
            let at = usize::try_from(s.offset).unwrap();
            assert_eq!(&image[at..at + s.bytes.len()], s.bytes, "{cs} {at}");
        }
        assert!(marked(&after, bad), "{cs}");
        assert_eq!(table(&after).entry(bad).unwrap(), BAD, "{cs}");
        for &c in lost.iter().chain([&stray]) {
            // Freed, or given to one of the new files, which are contiguous.
            assert_eq!(table(&after).entry(c).unwrap(), 0, "{cs} {c}");
        }
    }
}

#[test]
fn clusters_that_files_own_but_the_bitmap_has_free_are_marked_before_anything_is_written() {
    for (cs, clusters) in SIZES {
        let mut image = volume(cs, clusters);
        let first = kept_first(&image);
        set_bits(&mut image, &[first, first + 1], false);
        assert!(!report(&image).is_crash_safe(), "{cs}");
        refused(&image, None);

        let journal = Arc::new(Journal::default());
        let after = write_with(&image, WriteOptions::default(), &journal);
        assert!(report(&after).is_clean(), "{cs}: {:?}", report(&after));
        assert!(content(&after, "kept.bin") == KEPT.bytes(), "{cs}");
        assert_eq!(
            journal.notes(),
            ["2 clusters that files own marked used"],
            "{cs}"
        );

        // A journal that cannot keep the bytes: no write goes through, each time.
        let journal = Journal::full();
        let t = Arc::new(MemTarget::new(image.clone()));
        let opts = WriteOptions::default().with_repair(journal.clone());
        let fs = mount_writable(t.clone(), opts).unwrap();
        for _ in 0..2 {
            let error = add(&fs, "new.bin", &NEW).expect_err("refused");
            assert!(matches!(error, Error::ReadOnly { .. }), "{error}");
        }
        fs.writer().unwrap().close().unwrap();
        let now = t.snapshot();
        // Only the flags and the percentage in use in the boot sector may differ.
        assert!(now[113..] == image[113..], "{cs}");
        assert!(!marked(&now, first), "{cs}");
    }
}

#[test]
fn a_damaged_volume_is_refused_and_nothing_is_written() {
    for (cs, clusters) in SIZES {
        let mut image = volume(cs, clusters);
        lose(&mut image, 3);
        // A set checksum that is wrong.
        let set = root_at(&image) + KEPT_SET;
        image[set + 2] ^= 0xFF;
        refused(&image, Some(Arc::new(Journal::default())));
    }
}

#[test]
fn without_a_journal_or_with_one_that_cannot_keep_nothing_is_repaired() {
    for (cs, clusters) in SIZES {
        let mut image = volume(cs, clusters);
        let lost = lose(&mut image, 3);

        let t = Arc::new(MemTarget::new(image.clone()));
        let fs = mount_writable(t.clone(), WriteOptions::default()).unwrap();
        add(&fs, "new.bin", &NEW).unwrap();
        fs.writer().unwrap().close().unwrap();
        let plain = t.snapshot();

        let journal = Journal::full();
        let skipped = write_with(&image, WriteOptions::default(), &journal);
        let notes = journal.notes();
        assert!(
            notes.len() == 1 && notes[0].contains("repair skipped"),
            "{notes:?}"
        );

        for after in [plain, skipped] {
            let r = report(&after);
            assert!(r.is_crash_safe(), "{cs}: {r:?}");
            assert!(
                r.problems
                    .iter()
                    .any(|p| p.message.starts_with("3 clusters are marked used")),
                "{cs}: {r:?}"
            );
            for &c in &lost {
                assert!(marked(&after, c), "{cs}");
                assert_eq!(
                    table(&after).entry(c).unwrap(),
                    table(&image).entry(c).unwrap(),
                    "{cs}"
                );
            }
            assert!(content(&after, "new.bin") == NEW.bytes(), "{cs}");
        }
    }
}

#[test]
fn clusters_that_bitlocker_keeps_are_not_lost() {
    for (cs, clusters) in SIZES {
        let mut image = volume(cs, clusters);
        let kept = lose(&mut image, 4);
        let geo = geometry(&image);
        let start = geo.cluster_offset(kept[0]).unwrap();
        let range = start..start + 4 * u64::from(geo.cluster_size);
        lose(&mut image, 2);

        let journal = Arc::new(Journal::default());
        let opts = WriteOptions::default().under_bitlocker(vec![range]);
        let after = write_with(&image, opts, &journal);
        assert_eq!(
            journal.notes(),
            ["2 lost clusters freed, 2 stale FAT entries zeroed"],
            "{cs}"
        );
        for &c in &kept {
            assert!(marked(&after, c), "{cs}");
            assert_eq!(
                table(&after).entry(c).unwrap(),
                table(&image).entry(c).unwrap(),
                "{cs}"
            );
        }
    }
}

/// The slot after the set of the file added by [`volume`].
fn past_kept(image: &[u8]) -> usize {
    let set = root_at(image) + KEPT_SET;
    set + 32 * (usize::from(image[set + 1]) + 1)
}

/// Each way the walk can have missed something: nothing may be freed.
#[test]
fn a_walk_that_may_have_missed_a_file_frees_nothing() {
    type Hide = fn(&mut [u8]);
    let cases: [(&str, Hide); 6] = [
        ("a vendor allocation in a set", |image| {
            let set = root_at(image) + KEPT_SET;
            let slot = past_kept(image);
            assert_eq!(image[slot], 0);
            image[slot] = 0xE1;
            image[set + 1] += 1;
            reseal(image, set);
        }),
        ("a live set past the end of the folder", |image| {
            let set = root_at(image) + KEPT_SET;
            let len = past_kept(image) - set;
            image.copy_within(set..set + len, set + 5 * 32);
            image[set..set + len].fill(0);
        }),
        ("an entry of an unknown kind", |image| {
            let slot = past_kept(image);
            image[slot] = 0xA2;
        }),
        ("a second bitmap", |image| {
            let slot = past_kept(image);
            image[slot] = 0x81;
        }),
        ("a chain longer than its file", |image| {
            let set = root_at(image) + KEPT_SET;
            let first = kept_first(image);
            let n = u32::try_from(KEPT.len)
                .unwrap()
                .div_ceil(geometry(image).cluster_size);
            let edits: Vec<(u32, u32)> = (first..first + n)
                .map(|c| (c, c + 1))
                .chain([(first + n, END)])
                .collect();
            set_fat(image, &edits);
            set_bits(image, &[first + n], true);
            // No longer "no FAT chain".
            image[set + 32 + 1] &= !0x02;
            reseal(image, set);
        }),
        ("an empty file that names a cluster", |image| {
            let set = root_at(image) + KEPT_SET;
            image[set + 32 + 8..set + 32 + 16].fill(0);
            image[set + 32 + 24..set + 32 + 32].fill(0);
            reseal(image, set);
        }),
    ];
    for (what, hide) in cases {
        let mut image = volume(4096, 2000);
        let first = kept_first(&image);
        let lost = lose(&mut image, 3);
        hide(&mut image);
        let journal = Arc::new(Journal::default());
        let t = Arc::new(MemTarget::new(image.clone()));
        let opts = WriteOptions::default().with_repair(journal.clone());
        let fs = mount_writable(t.clone(), opts).unwrap_or_else(|e| panic!("{what}: {e}"));
        dir(&fs, "d").unwrap();
        fs.writer().unwrap().close().unwrap();
        assert!(journal.saved().is_empty(), "{what}");
        let notes = journal.notes();
        assert!(
            notes.len() == 1 && notes[0].contains("may have missed"),
            "{what}: {notes:?}"
        );
        let after = t.snapshot();
        for c in lost.into_iter().chain([first]) {
            assert!(marked(&after, c), "{what} {c}");
        }
    }
}

#[test]
fn an_up_case_table_in_pieces_is_followed_by_its_chain() {
    let mut image = blank(512, 300);
    // A table of four clusters: the first 0x300 units one by one, the rest as one identity run.
    let mut long: Vec<u8> = Vec::new();
    for unit in 0..0x300u16 {
        let up = if (0x61..=0x7A).contains(&unit) {
            unit - 0x20
        } else {
            unit
        };
        long.extend_from_slice(&up.to_le_bytes());
    }
    long.extend_from_slice(&0xFFFFu16.to_le_bytes());
    long.extend_from_slice(&0u16.wrapping_sub(0x300).to_le_bytes());
    assert!(long.len() > 1536);
    let geo = geometry(&image);
    let at = |c: u32| usize::try_from(geo.cluster_offset(c).unwrap()).unwrap();
    // Every second cluster.
    let chain: [u32; 4] = [100, 102, 104, 106];
    for (&c, piece) in chain.iter().zip(long.chunks(512)) {
        image[at(c)..at(c) + piece.len()].copy_from_slice(piece);
    }
    let entry = root_at(&image) + 64;
    let old = u32::from_le_bytes(image[entry + 20..entry + 24].try_into().unwrap());
    // The blank volume's own table takes two clusters; both are freed.
    let old_len = u32::try_from(small_table().len().div_ceil(512)).unwrap();
    let olds: Vec<u32> = (old..old + old_len).collect();
    let mut edits = vec![(100, 102), (102, 104), (104, 106), (106, END)];
    edits.extend(olds.iter().map(|&c| (c, 0)));
    set_fat(&mut image, &edits);
    set_bits(&mut image, &chain, true);
    set_bits(&mut image, &olds, false);
    image[entry + 4..entry + 8].copy_from_slice(&table_checksum(&long).to_le_bytes());
    image[entry + 20..entry + 24].copy_from_slice(&chain[0].to_le_bytes());
    image[entry + 24..entry + 32].copy_from_slice(&(long.len() as u64).to_le_bytes());

    assert!(report(&image).is_clean(), "{:?}", report(&image));
}

#[test]
fn a_cut_during_a_repair_leaves_only_leftovers() {
    let mut image = volume(512, 6000);
    lose(&mut image, 40);
    for mode in [CutMode::Fail, CutMode::DropSilently, CutMode::TearSector] {
        let cuts = run_crash_cuts(
            mode,
            &mut || image.clone(),
            &mut |device: Arc<dyn BlockTarget>| {
                let opts = WriteOptions::default().with_repair(Arc::new(Journal::default()));
                let fs = mount_writable(device, opts)?;
                let r = add(&fs, "new.bin", &NEW);
                let _ = fs.writer().unwrap().close();
                r
            },
            &mut |_, image| {
                let r = report(image);
                if !r.is_crash_safe() {
                    return Err(format!("damage: {:?}", r.problems));
                }
                if content(image, "kept.bin") != KEPT.bytes() {
                    return Err("the kept file changed".into());
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(cuts.is_clean(), "{mode:?}: {cuts}");
    }
}

/// The oracle run against images made by `mkfs.exfat`, with `fsck.exfat -n` between the steps:
/// `ATLAS_EXFAT_ORACLE=seed:<image>` writes one file, `lose:<image>` chains clusters that
/// nothing names, `unmark:<image>` also frees the file's first cluster in the bitmap, and
/// `repair:<image>` mounts with a journal and writes one more file.
#[test]
#[ignore = "needs an image from mkfs.exfat"]
#[allow(clippy::print_stdout)]
fn repair_an_image_from_outside() {
    let Ok(job) = std::env::var("ATLAS_EXFAT_ORACLE") else {
        return;
    };
    let (phase, path) = job.split_once(':').unwrap();
    let mut image = std::fs::read(path).unwrap();
    match phase {
        "lose" => {
            lose(&mut image, 40);
            lose(&mut image, 1);
        }
        "unmark" => {
            lose(&mut image, 40);
            let fs = crate::mount(source(&image)).unwrap();
            let node = ops::find(&fs, "kept.bin").unwrap();
            let first = fs.meta_at(node).unwrap().first_cluster;
            set_bits(&mut image, &[first], false);
        }
        _ => {
            let t = Arc::new(MemTarget::new(image));
            let journal = Arc::new(Journal::default());
            let start = std::time::Instant::now();
            let opts = WriteOptions::default().with_repair(journal.clone());
            let fs = mount_writable(t.clone(), opts).unwrap();
            println!("mount and check: {:?}", start.elapsed());
            // A name the image does not have yet: each run is its own process.
            let name = if phase == "seed" {
                "kept.bin".to_owned()
            } else {
                format!("new-{}.bin", std::process::id())
            };
            let start = std::time::Instant::now();
            add(&fs, &name, &KEPT).unwrap();
            println!("first write: {:?}", start.elapsed());
            fs.writer().unwrap().close().unwrap();
            println!("{:?}", journal.notes());
            image = t.snapshot();
            if phase == "repair" {
                assert!(content(&image, "kept.bin") == KEPT.bytes());
            }
        }
    }
    std::fs::write(path, image).unwrap();
}

#[test]
fn the_preflight_takes_the_journal_into_account_as_the_mount_does() {
    // Clusters a file owns that the bitmap calls free: refused without a repair journal, allowed
    // with one. The preflight must say what the mount says, both times.
    for (cs, clusters) in SIZES {
        let mut image = volume(cs, clusters);
        let first = kept_first(&image);
        set_bits(&mut image, &[first], false);
        let without = mount_writable(
            Arc::new(MemTarget::new(image.clone())),
            WriteOptions::default(),
        )
        .err()
        .expect("no journal: refused");
        let check = super::write_check(source(&image)).expect_err("so is the preflight");
        assert_eq!(check.to_string(), without.to_string(), "{cs}");
        let journal = Arc::new(Journal::default());
        let opts = || WriteOptions::default().with_repair(journal.clone());
        super::write_check_with(source(&image), opts()).expect("a journal: allowed");
        mount_writable(Arc::new(MemTarget::new(image.clone())), opts()).expect("and the mount");
        assert!(journal.saved().is_empty(), "a preflight keeps nothing");
    }
}

#[test]
fn the_preflight_refuses_a_damaged_volume_as_the_mount_does() {
    for (cs, clusters) in SIZES {
        let mut image = volume(cs, clusters);
        // A set checksum that is wrong.
        let set = root_at(&image) + KEPT_SET;
        image[set + 2] ^= 0xFF;
        let mount = mount_writable(
            Arc::new(MemTarget::new(image.clone())),
            WriteOptions::default(),
        )
        .err()
        .expect("the mount refuses damage");
        assert!(matches!(mount, Error::ReadOnly { .. }), "{mount:?}");
        let check = super::write_check(source(&image)).expect_err("so does the preflight");
        assert_eq!(check.to_string(), mount.to_string(), "{cs}");
    }
}

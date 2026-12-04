// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! The writer against the reader and the release bar's test kit.

use std::sync::Arc;

use atlas_fs_core::fs::{
    DirBatch, DirProgress, FileAttributes, FileSystem, NewTimes, NodeId, NodeKind, SetTimes,
    Stream, Timestamp,
};
use atlas_fs_core::io::block::{BlockTarget, MemSource, MemTarget};
use atlas_fs_core::testkit::ops::{self, Data, Op, Step};
use atlas_fs_core::testkit::{CrashCuts, CutMode, run_crash_cuts};

use super::{WriteOptions, mount_writable};
use crate::test_volume::blank;

const GO: fn(u64) -> std::ops::ControlFlow<()> = |_| std::ops::ControlFlow::Continue(());

fn open(image: Vec<u8>) -> (Arc<MemTarget>, super::ExFatWrite) {
    let target = Arc::new(MemTarget::new(image));
    let fs = mount_writable(target.clone(), WriteOptions::new(3600)).expect("mount writable");
    (target, fs)
}

fn names(fs: &dyn FileSystem, dir: NodeId) -> Vec<String> {
    let mut stream = fs.read_dir(dir).unwrap();
    let mut batch = DirBatch::default();
    let mut out = Vec::new();
    loop {
        batch.clear();
        let p = stream.next_batch(&mut batch, 64).unwrap();
        out.extend(batch.iter().map(|e| e.name.to_owned()));
        if p == DirProgress::Done {
            out.sort();
            return out;
        }
    }
}

fn read(fs: &dyn FileSystem, node: NodeId) -> Vec<u8> {
    let s = fs.open(node, Stream::Data).unwrap();
    let mut b = vec![0u8; usize::try_from(s.len()).unwrap()];
    s.read_at(0, &mut b).unwrap();
    b
}

fn report_of(image: &[u8]) -> atlas_fs_core::fs::CheckReport {
    super::check(Arc::new(MemSource::new(image.to_vec()))).expect("check")
}

fn create(fs: &dyn FileSystem, parent: NodeId, name: &str, len: u64, seed: u8) -> NodeId {
    let data = Data { len, seed: u64::from(seed) };
    fs.writer()
        .unwrap()
        .create_file(
            parent,
            name,
            &mut data.reader(),
            len,
            &NewTimes::default(),
            &mut GO.clone(),
        )
        .unwrap()
}

#[test]
fn every_operation_reads_back_and_survives_a_remount() {
    for (cs, clusters) in [(512u32, 6000u32), (4096, 3000), (32768, 600)] {
        let (target, fs) = open(blank(cs, clusters));
        let w = fs.writer().unwrap();
        let root = fs.root();
        let folder = w
            .create_dir(root, "New Folder", &NewTimes::default())
            .unwrap();
        let data = Data { len: 5000, seed: 9u64 };
        let f = create(&fs, folder, "a long file name.txt", 5000, 9);
        assert_eq!(read(&fs, f), data.bytes(), "{cs}");
        let tiny = create(&fs, root, "tiny.bin", 3, 1);
        let empty = create(&fs, root, "empty", 0, 0);
        assert!(read(&fs, empty).is_empty());
        assert_eq!(names(&fs, root), ["New Folder", "empty", "tiny.bin"]);
        // A name that differs by case only is the same name.
        let err = w
            .create_file(root, "TINY.BIN", &mut Data { len: 1, seed: 1 }.reader(), 1, &NewTimes::default(), &mut GO.clone())
            .unwrap_err();
        assert!(matches!(err, atlas_fs_core::error::Error::AlreadyExists { .. }), "{err:?}");
        w.check_name(root, "Ünïcode ✓.txt").unwrap();
        assert!(w.check_name(root, "bad:name").is_err());
        // Overwrite grows and shrinks.
        let big = Data { len: 20_000, seed: 3 };
        w.overwrite(tiny, &mut big.reader(), big.len, &NewTimes::default(), &mut GO.clone())
            .unwrap();
        assert_eq!(read(&fs, tiny), big.bytes(), "{cs}");
        let small = Data { len: 10, seed: 4 };
        w.overwrite(tiny, &mut small.reader(), small.len, &NewTimes::default(), &mut GO.clone())
            .unwrap();
        assert_eq!(read(&fs, tiny), small.bytes());
        // Renames: in place (same slot count), longer (new set), case only, a move.
        w.rename(tiny, root, "TINY.bin").unwrap();
        assert_eq!(names(&fs, root), ["New Folder", "TINY.bin", "empty"]);
        w.rename(tiny, root, "a name that is longer than the first one by far.bin")
            .unwrap();
        let moved = fs
            .lookup(root, "a name that is longer than the first one by far.bin")
            .unwrap()
            .unwrap();
        w.rename(moved, folder, "moved.bin").unwrap();
        assert_eq!(read(&fs, fs.lookup(folder, "moved.bin").unwrap().unwrap()), small.bytes());
        assert_eq!(names(&fs, root), ["New Folder", "empty"]);
        // Remove: a non-empty folder is refused, files and an empty folder go.
        assert!(matches!(w.remove(folder), Err(atlas_fs_core::error::Error::NotEmpty)));
        w.remove(fs.lookup(folder, "moved.bin").unwrap().unwrap()).unwrap();
        w.remove(f).unwrap();
        w.remove(folder).unwrap();
        w.remove(empty).unwrap();
        assert!(names(&fs, root).is_empty(), "{cs}");
        assert!(report_of(&target.snapshot()).is_crash_safe());
        w.close().unwrap();
        let image = target.snapshot();
        let report = report_of(&image);
        assert!(report.is_clean(), "{cs}: {report:?}");
        // Everything given back: a fresh blank volume's free space.
        // (A folder keeps the clusters it grew to, so only the roomy sizes
        // can be compared.)
        if cs >= 4096 {
            let again = crate::mount(Arc::new(MemSource::new(image.clone()))).unwrap();
            let fresh = crate::mount(Arc::new(MemSource::new(blank(cs, clusters)))).unwrap();
            assert_eq!(again.info().free_bytes, fresh.info().free_bytes, "{cs}");
        }
    }
}

#[test]
fn attributes_and_times_are_kept() {
    let (target, fs) = open(blank(4096, 2000));
    let w = fs.writer().unwrap();
    let f = create(&fs, fs.root(), "a.txt", 100, 1);
    w.set_attributes(f, FileAttributes(FileAttributes::HIDDEN | FileAttributes::READ_ONLY))
        .unwrap();
    let t = Timestamp::from_unix_nanos(1_700_000_000_123_000_000);
    w.set_times(f, &SetTimes { modified: Some(t), created: Some(t), ..SetTimes::default() })
        .unwrap();
    let m = fs.metadata(f).unwrap();
    assert!(m.flags.contains(atlas_fs_core::fs::EntryFlags::HIDDEN));
    assert_eq!(m.modified.unwrap().unix_nanos() / 10_000_000, 1_700_000_000_123_000_000 / 10_000_000);
    assert_eq!(m.kind, NodeKind::File);
    w.close().unwrap();
    assert!(report_of(&target.snapshot()).is_clean());
}

#[test]
fn a_volume_left_dirty_is_refused() {
    let (target, fs) = open(blank(4096, 2000));
    drop(fs);
    // The mount set VolumeDirty and nothing cleared it.
    let err = mount_writable(target.clone(), WriteOptions::default()).err().unwrap();
    assert!(matches!(err, atlas_fs_core::error::Error::ReadOnly { .. }), "{err:?}");
    assert!(!report_of(&target.snapshot()).is_crash_safe() || report_of(&target.snapshot()).problems.iter().all(|p| p.kind == atlas_fs_core::fs::ProblemKind::Leftover));
}

#[test]
fn a_folder_grows_in_place_and_as_a_chain() {
    for blocked in [false, true] {
        let (target, fs) = open(blank(4096, 4000));
        let w = fs.writer().unwrap();
        let root = fs.root();
        let dir = w.create_dir(root, "many", &NewTimes::default()).unwrap();
        if blocked {
            // The cluster after the folder is taken: growth has to chain it.
            create(&fs, root, "blocker", 1, 1);
        }
        for i in 0..300u32 {
            create(&fs, dir, &format!("file number {i:05}.txt"), 16, (i % 251) as u8);
        }
        let listed = names(&fs, dir);
        assert_eq!(listed.len(), 300, "{blocked}");
        let n = fs.lookup(dir, "FILE NUMBER 00123.TXT").unwrap().unwrap();
        assert_eq!(read(&fs, n), Data { len: 16, seed: 123 }.bytes());
        w.close().unwrap();
        let image = target.snapshot();
        let report = report_of(&image);
        assert!(report.is_clean(), "{blocked}: {report:?}");
        // The next mount sees the same folder.
        let (_t, again) = open(image);
        let dir = again.lookup(again.root(), "many").unwrap().unwrap();
        assert_eq!(names(&again, dir).len(), 300);
        // Remove them all, then the folder: the space is back.
        let w = again.writer().unwrap();
        for name in names(&again, dir) {
            w.remove(again.lookup(dir, &name).unwrap().unwrap()).unwrap();
        }
        w.remove(dir).unwrap();
    }
}

#[test]
fn a_folder_cannot_move_into_itself() {
    let (_t, fs) = open(blank(4096, 2000));
    let w = fs.writer().unwrap();
    let a = w.create_dir(fs.root(), "a", &NewTimes::default()).unwrap();
    let b = w.create_dir(a, "b", &NewTimes::default()).unwrap();
    assert!(w.rename(a, b, "a").is_err());
    w.rename(b, fs.root(), "b").unwrap();
    assert_eq!(names(&fs, fs.root()), ["a", "b"]);
}

const MODES: [CutMode; 3] = [CutMode::Fail, CutMode::DropSilently, CutMode::TearSector];

fn cluster_size(image: &[u8]) -> u64 {
    u64::from(crate::boot::parse(&image[..512]).unwrap().cluster_size)
}

/// A volume holding what `op` sets up, closed.
fn prepared(blank: Vec<u8>, op: &Op) -> Vec<u8> {
    let (t, fs) = open(blank);
    op.prepare(&fs).unwrap();
    fs.writer().unwrap().close().unwrap();
    let image = t.snapshot();
    let report = report_of(&image);
    assert!(report.is_clean(), "{} setup: {report:?}", op.name);
    image
}

/// What a cut-off `op` may leave: no damage, and the files as they were
/// before it or are after it (a rename may show both names; a run of
/// creations stops anywhere).
fn judge(op: &Op, image: &[u8]) -> Result<(), String> {
    let report = report_of(image);
    if !report.is_crash_safe() {
        return Err(format!("damage: {:?}", report.problems));
    }
    let fs = crate::mount(Arc::new(MemSource::new(image.to_vec()))).map_err(|e| format!("mount: {e}"))?;
    let (before, after) = (op.before(), op.after());
    let mut wanted = vec![before.clone(), after.clone()];
    if op.steps.iter().any(|s| matches!(s, Step::Rename(..))) {
        let mut both = before.clone();
        both.0.extend(after.0.clone());
        wanted.push(both);
    }
    if op.name == "many-files"
        && let Ok(many) = ops::find(&fs, "many")
    {
        let n = names(&fs, many).len();
        let mut part = op.clone();
        part.steps.truncate(n + 1);
        wanted.push(part.after());
    }
    let mut found = Vec::new();
    for tree in &wanted {
        let wrong = ops::verify(&fs, tree, true, &[]);
        if wrong.is_empty() {
            return Ok(());
        }
        found.push(wrong.into_iter().take(4).collect::<Vec<_>>());
    }
    Err(format!("neither before nor after: {found:?}"))
}

fn cuts(blank: &[u8], op: &Op, mode: CutMode) -> CrashCuts {
    let image = prepared(blank.to_vec(), op);
    run_crash_cuts(
        mode,
        &mut || image.clone(),
        &mut |device: Arc<dyn BlockTarget>| {
            let fs = mount_writable(device, WriteOptions::default())?;
            let r = op.run(&fs);
            let _ = fs.writer().unwrap().close();
            r
        },
        &mut |_, image| judge(op, image),
    )
    .unwrap()
}

#[test]
fn the_standard_operations_survive_a_cut_anywhere() {
    for (cs, clusters) in [(4096u32, 4000u32), (32768, 1200)] {
        let blank = blank(cs, clusters);
        for op in ops::standard(cluster_size(&blank)).into_iter().filter(|o| !o.heavy) {
            for mode in MODES {
                let report = cuts(&blank, &op, mode);
                assert!(report.is_clean(), "{cs} {} {mode:?}: {report}", op.name);
            }
        }
    }
}

/// Renames that put the set somewhere else.
fn moving_renames() -> Vec<Op> {
    let d = |len, seed| Data { len, seed };
    let p = String::from;
    let longer = "a much longer name that needs more entries.txt";
    let op = |name, setup, steps| Op {
        name,
        setup,
        steps,
        heavy: false,
    };
    vec![
        op(
            "rename-longer",
            vec![Step::Create(p("short.txt"), d(3000, 1))],
            vec![Step::Rename(p("short.txt"), p(longer))],
        ),
        op(
            "move-folder",
            vec![
                Step::Folder(p("a")),
                Step::Folder(p("b")),
                Step::Folder(p("a/moves")),
                Step::Create(p("a/moves/inside"), d(100, 2)),
            ],
            vec![Step::Rename(p("a/moves"), p("b/moves"))],
        ),
    ]
}

#[test]
fn renames_that_move_sets_survive_a_cut_anywhere() {
    let blank = blank(4096, 4000);
    for op in &moving_renames() {
        for mode in MODES {
            let report = cuts(&blank, op, mode);
            assert!(report.is_clean(), "{} {mode:?}: {report}", op.name);
        }
    }
}

#[test]
fn the_check_names_damage_and_leftovers() {
    let (target, fs) = open(blank(4096, 2000));
    let f = create(&fs, fs.root(), "keep.bin", 9000, 5);
    let at = fs.metadata(f).unwrap();
    let _ = at;
    fs.writer().unwrap().close().unwrap();
    let image = target.snapshot();
    assert!(report_of(&image).is_clean());
    let heap = crate::boot::parse(&image[..512]).unwrap().heap_offset as usize;
    // A bit set in the bitmap that nothing owns: a leftover.
    let mut lost = image.clone();
    let bitmap_at = heap; // the bitmap is cluster 2
    lost[bitmap_at + 100] |= 1;
    let r = report_of(&lost);
    assert!(r.is_crash_safe() && !r.is_clean(), "{r:?}");
    // A bit cleared that something owns: damage.
    let mut owned = image.clone();
    owned[bitmap_at] = 0;
    assert!(!report_of(&owned).is_crash_safe());
    // A wrong set checksum: damage.
    let mut bad = image.clone();
    let root = heap + 4096 * 2; // bitmap (1), up-case (1), root: cluster 4
    let _ = root;
    let g = crate::boot::parse(&image[..512]).unwrap();
    let root_at = usize::try_from(g.cluster_offset(g.root_cluster).unwrap()).unwrap();
    let set_at = root_at + 3 * 32;
    assert_eq!(bad[set_at], 0x85);
    bad[set_at + 2] ^= 0xFF;
    assert!(!report_of(&bad).is_crash_safe());
}

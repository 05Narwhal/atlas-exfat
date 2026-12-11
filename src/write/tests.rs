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

#[test]
fn a_write_after_a_close_marks_the_volume_dirty_again() {
    let (target, fs) = open(blank(4096, 2000));
    let w = fs.writer().unwrap();
    w.create_dir(fs.root(), "first", &NewTimes::default())
        .unwrap();
    w.close().unwrap();
    assert!(report_of(&target.snapshot()).is_clean(), "closed");
    // The app closes a volume that has been quiet and goes on writing when asked.
    w.create_dir(fs.root(), "second", &NewTimes::default())
        .unwrap();
    let open_again = report_of(&target.snapshot());
    assert!(!open_again.is_clean(), "VolumeDirty is back");
    assert!(open_again.is_crash_safe(), "{open_again:?}");
    w.close().unwrap();
    assert!(report_of(&target.snapshot()).is_clean(), "closed again");
    let again = mount_writable(
        Arc::new(MemTarget::new(target.snapshot())),
        WriteOptions::default(),
    )
    .expect("a volume closed twice mounts");
    assert_eq!(names(&again, again.root()), ["first", "second"]);
}

fn create(fs: &dyn FileSystem, parent: NodeId, name: &str, len: u64, seed: u8) -> NodeId {
    let data = Data {
        len,
        seed: u64::from(seed),
    };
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
        let data = Data {
            len: 5000,
            seed: 9u64,
        };
        let f = create(&fs, folder, "a long file name.txt", 5000, 9);
        assert_eq!(read(&fs, f), data.bytes(), "{cs}");
        let tiny = create(&fs, root, "tiny.bin", 3, 1);
        let empty = create(&fs, root, "empty", 0, 0);
        // An empty file says "allocation possible" and nothing else.
        assert!(report_of(&target.snapshot()).is_crash_safe());
        assert!(
            report_of(&target.snapshot())
                .problems
                .iter()
                .all(|p| !p.message.contains("no FAT chain"))
        );
        assert!(read(&fs, empty).is_empty());
        assert_eq!(names(&fs, root), ["New Folder", "empty", "tiny.bin"]);
        // A name that differs by case only is the same name.
        let err = w
            .create_file(
                root,
                "TINY.BIN",
                &mut Data { len: 1, seed: 1 }.reader(),
                1,
                &NewTimes::default(),
                &mut GO.clone(),
            )
            .unwrap_err();
        assert!(
            matches!(err, atlas_fs_core::error::Error::AlreadyExists { .. }),
            "{err:?}"
        );
        w.check_name(root, "Ünïcode ✓.txt").unwrap();
        assert!(w.check_name(root, "bad:name").is_err());
        // Overwrite grows and shrinks.
        let big = Data {
            len: 20_000,
            seed: 3,
        };
        w.overwrite(
            tiny,
            &mut big.reader(),
            big.len,
            &NewTimes::default(),
            &mut GO.clone(),
        )
        .unwrap();
        assert_eq!(read(&fs, tiny), big.bytes(), "{cs}");
        let small = Data { len: 10, seed: 4 };
        w.overwrite(
            tiny,
            &mut small.reader(),
            small.len,
            &NewTimes::default(),
            &mut GO.clone(),
        )
        .unwrap();
        assert_eq!(read(&fs, tiny), small.bytes());
        // Renames: in place (same slot count), longer (new set), case only, a move.
        w.rename(tiny, root, "TINY.bin").unwrap();
        assert_eq!(names(&fs, root), ["New Folder", "TINY.bin", "empty"]);
        w.rename(
            tiny,
            root,
            "a name that is longer than the first one by far.bin",
        )
        .unwrap();
        let moved = fs
            .lookup(root, "a name that is longer than the first one by far.bin")
            .unwrap()
            .unwrap();
        w.rename(moved, folder, "moved.bin").unwrap();
        assert_eq!(
            read(&fs, fs.lookup(folder, "moved.bin").unwrap().unwrap()),
            small.bytes()
        );
        assert_eq!(names(&fs, root), ["New Folder", "empty"]);
        // Remove: a non-empty folder is refused, files and an empty folder go.
        assert!(matches!(
            w.remove(folder),
            Err(atlas_fs_core::error::Error::NotEmpty)
        ));
        w.remove(fs.lookup(folder, "moved.bin").unwrap().unwrap())
            .unwrap();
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
    w.set_attributes(
        f,
        FileAttributes(FileAttributes::HIDDEN | FileAttributes::READ_ONLY),
    )
    .unwrap();
    let t = Timestamp::from_unix_nanos(1_700_000_000_123_000_000);
    w.set_times(
        f,
        &SetTimes {
            modified: Some(t),
            created: Some(t),
            ..SetTimes::default()
        },
    )
    .unwrap();
    let m = fs.metadata(f).unwrap();
    assert!(m.flags.contains(atlas_fs_core::fs::EntryFlags::HIDDEN));
    assert_eq!(
        m.modified.unwrap().unix_nanos() / 10_000_000,
        1_700_000_000_123_000_000 / 10_000_000
    );
    assert_eq!(m.kind, NodeKind::File);
    w.close().unwrap();
    assert!(report_of(&target.snapshot()).is_clean());
}

#[test]
fn the_write_check_passes_a_clean_volume_writes_nothing_and_refuses_a_dirty_one() {
    use atlas_fs_core::io::block::BlockSource;
    let clean = blank(4096, 2000);
    let source: Arc<dyn BlockSource> = Arc::new(MemSource::new(clean.clone()));
    super::write_check(source).expect("a clean volume can be written");
    let (target, _fs) = open(clean);
    let source: Arc<dyn BlockSource> = Arc::new(MemSource::new(target.snapshot()));
    let error = super::write_check(source).expect_err("a volume left dirty is refused");
    assert!(error.to_string().contains("not removed cleanly"), "{error}");
}

#[test]
fn a_volume_left_dirty_is_refused() {
    let (target, fs) = open(blank(4096, 2000));
    drop(fs);
    // The mount set VolumeDirty and nothing cleared it.
    let err = mount_writable(target.clone(), WriteOptions::default())
        .err()
        .unwrap();
    assert!(
        matches!(err, atlas_fs_core::error::Error::ReadOnly { .. }),
        "{err:?}"
    );
    assert!(
        !report_of(&target.snapshot()).is_crash_safe()
            || report_of(&target.snapshot())
                .problems
                .iter()
                .all(|p| p.kind == atlas_fs_core::fs::ProblemKind::Leftover)
    );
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
            create(
                &fs,
                dir,
                &format!("file number {i:05}.txt"),
                16,
                (i % 251) as u8,
            );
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
            w.remove(again.lookup(dir, &name).unwrap().unwrap())
                .unwrap();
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
    let fs = crate::mount(Arc::new(MemSource::new(image.to_vec())))
        .map_err(|e| format!("mount: {e}"))?;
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
        for op in ops::standard(cluster_size(&blank))
            .into_iter()
            .filter(|o| !o.heavy)
        {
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

/// A volume as BitLocker To Go leaves one inside (measured, Windows 11): a run of clusters marked used in
/// the bitmap that no directory entry owns. Made here by writing a file and deleting only its entry set.
/// Returns the image and the byte range of the clusters.
fn volume_with_a_reserved_run() -> (Vec<u8>, std::ops::Range<u64>) {
    let (target, fs) = open(blank(4096, 2000));
    let w = fs.writer().unwrap();
    create(&fs, fs.root(), "keeper", 100, 1);
    create(&fs, fs.root(), "reserved", 20_000, 2);
    w.close().unwrap();
    let mut image = target.snapshot();
    let boot = crate::boot::parse(&image[..512]).unwrap();
    let root = usize::try_from(boot.heap_offset).unwrap()
        + usize::try_from(boot.root_cluster - 2).unwrap()
            * usize::try_from(boot.cluster_size).unwrap();
    let mut range = None;
    let mut at = root;
    while image[at] != 0 {
        if image[at] == 0x85 {
            let secondary = usize::from(image[at + 1]);
            let stream = at + 32;
            let first = u32::from_le_bytes(image[stream + 20..stream + 24].try_into().unwrap());
            let len = u64::from_le_bytes(image[stream + 24..stream + 32].try_into().unwrap());
            // The name entries come after the stream entry: the name is UTF-16.
            let name: Vec<u16> = (2..=secondary)
                .flat_map(|i| {
                    (0..15).map(move |k| {
                        let o = at + 32 * i + 2 + 2 * k;
                        (o, k)
                    })
                })
                .map(|(o, _)| u16::from_le_bytes([image[o], image[o + 1]]))
                .collect();
            if String::from_utf16_lossy(&name).starts_with("reserved") {
                let start = boot.heap_offset + u64::from(first - 2) * u64::from(boot.cluster_size);
                let end = start + len.next_multiple_of(u64::from(boot.cluster_size));
                range = Some(start..end);
                for i in 0..=secondary {
                    image[at + 32 * i] &= 0x7F;
                }
            }
            at += 32 * (secondary + 1);
        } else {
            at += 32;
        }
    }
    (image, range.expect("the file's entry set"))
}

#[test]
fn clusters_that_bitlocker_keeps_are_not_lost_not_handed_out_and_a_free_run_is_refused() {
    let (image, range) = volume_with_a_reserved_run();
    // Without the ranges the volume has clusters nobody owns.
    assert!(!report_of(&image).is_clean());
    // With them it is clean.
    let with = super::check::run(
        Arc::new(MemSource::new(image.clone())),
        false,
        std::slice::from_ref(&range),
    )
    .unwrap();
    assert!(with.is_clean(), "{with:?}");
    // Mounted with them, a lot of writes never land in the range.
    let target = Arc::new(MemTarget::new(image.clone()));
    let opts = WriteOptions::new(0).under_bitlocker(vec![range.clone()]);
    let fs = mount_writable(target.clone(), opts).unwrap();
    for i in 0..40 {
        create(&fs, fs.root(), &format!("new {i}"), 9_000, i as u8);
    }
    assert!(fs.writer().unwrap().check().unwrap().is_clean());
    fs.writer().unwrap().close().unwrap();
    let after = target.snapshot();
    assert!(
        after[usize::try_from(range.start).unwrap()..usize::try_from(range.end).unwrap()]
            == image[usize::try_from(range.start).unwrap()..usize::try_from(range.end).unwrap()],
        "a write reached BitLocker's clusters"
    );
    // A range whose clusters are free is refused: writing could overwrite what BitLocker keeps.
    let free = range.end + 8192..range.end + 12_288;
    let error = mount_writable(
        Arc::new(MemTarget::new(image.clone())),
        WriteOptions::new(0).under_bitlocker(vec![free]),
    )
    .err()
    .expect("refused");
    assert!(error.to_string().contains("BitLocker"), "{error}");
    // So is one in the boot region or past the heap.
    for bad in [0..4096, (1 << 40)..(1 << 40) + 4096] {
        assert!(
            mount_writable(
                Arc::new(MemTarget::new(image.clone())),
                WriteOptions::new(0).under_bitlocker(vec![bad]),
            )
            .is_err()
        );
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

/// A volume file for the outside checkers: a bare image, or a disk image
/// (a fixed VHD) with an MBR whose first partition is the volume.
fn volume_of(path: &std::path::Path) -> Arc<dyn BlockTarget> {
    use atlas_fs_core::io::block::WritableSlice;
    use atlas_fs_core::io::file::FileTarget;
    let file: Arc<dyn BlockTarget> = Arc::new(FileTarget::open(path).unwrap());
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    let mut mbr = [0u8; 512];
    file.read_at(0, &mut mbr).unwrap();
    if name.ends_with(".img") {
        return file;
    }
    let le = |at: usize| u64::from(u32::from_le_bytes(mbr[at..at + 4].try_into().unwrap()));
    let (start, count) = (le(446 + 8) * 512, le(446 + 12) * 512);
    Arc::new(WritableSlice::new(file, start, count).unwrap())
}

/// The time [`mark`] sets: 2023-11-14 22:13:20 UTC.
const MARK_TIME: i64 = 1_700_000_000;

fn try_mark(fs: &dyn FileSystem, path: &str) -> atlas_fs_core::error::Result<()> {
    let node = ops::find(fs, path)?;
    let writer = fs.writer().unwrap();
    writer.set_attributes(
        node,
        FileAttributes(
            FileAttributes::READ_ONLY | FileAttributes::HIDDEN | FileAttributes::ARCHIVE,
        ),
    )?;
    writer.set_times(
        node,
        &SetTimes {
            modified: Some(Timestamp::from_unix(MARK_TIME, 0)),
            ..SetTimes::default()
        },
    )
}

#[test]
fn attributes_and_times_survive_cuts_and_read_back() {
    let op = Op {
        name: "marks",
        setup: vec![Step::Create(
            "marked.txt".into(),
            Data { len: 700, seed: 3 },
        )],
        steps: vec![],
        heavy: false,
    };
    let image = prepared(blank(4096, 2000), &op);
    for mode in MODES {
        let report = run_crash_cuts(
            mode,
            &mut || image.clone(),
            &mut |device: Arc<dyn BlockTarget>| {
                let fs = mount_writable(device, WriteOptions::new(3600))?;
                try_mark(&fs, "marked.txt")?;
                fs.writer().unwrap().close()
            },
            &mut |_, image| {
                let report = report_of(image);
                if !report.is_crash_safe() {
                    return Err(format!("damage: {:?}", report.problems));
                }
                let fs = crate::mount(Arc::new(MemSource::new(image.to_vec())))
                    .map_err(|e| e.to_string())?;
                let node = ops::find(&fs, "marked.txt").map_err(|e| e.to_string())?;
                if read(&fs, node) != (Data { len: 700, seed: 3 }).bytes() {
                    return Err("the contents changed".into());
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(report.is_clean(), "{mode:?}: {report}");
    }
    let (target, fs) = open(image.clone());
    try_mark(&fs, "marked.txt").unwrap();
    fs.writer().unwrap().close().unwrap();
    let again = crate::mount(Arc::new(MemSource::new(target.snapshot()))).unwrap();
    let md = again
        .metadata(ops::find(&again, "marked.txt").unwrap())
        .unwrap();
    // The zone is stored beside the time: the reader gives UTC.
    assert_eq!(md.modified.map(|t| t.unix_seconds()), Some(MARK_TIME));
}

/// The operations of [`outside_images`], with every path under `under`.
fn outside_op(under: &str, big: u64) -> Op {
    let d = |len: u64, seed: u64| Data { len, seed };
    let p = |s: &str| format!("{under}{s}");
    let mut steps = Vec::new();
    if let Some(folder) = under.strip_suffix('/') {
        steps.push(Step::Folder(folder.to_owned()));
    }
    steps.extend([
        Step::Folder(p("docs")),
        Step::Folder(p("docs/deep")),
        Step::Create(p("Hello World.txt"), d(100, 1)),
        Step::Create(p("UPPER.TXT"), d(0, 2)),
        Step::Create(p("lower.txt"), d(1, 3)),
        Step::Create(p("MiXed.Txt"), d(4097, 4)),
        Step::Create(p("\u{dc}n\u{ef}code name \u{2713}.txt"), d(70_000, 5)),
        Step::Create(p("a b.txt"), d(513, 6)),
        Step::Create(p(".hidden"), d(12, 7)),
        Step::Create(p("two.dots.txt"), d(3, 8)),
        Step::Create(p("docs/deep/big.bin"), d(big, 9)),
        Step::Folder(p("many")),
    ]);
    for i in 0..6 {
        steps.push(Step::Create(
            p(&format!("long file name {i}.txt")),
            d(10 + i, 20 + i),
        ));
    }
    for i in 0..300 {
        steps.push(Step::Create(
            p(&format!("many/file {i:05}")),
            d(16, 100 + i),
        ));
    }
    steps.extend([
        Step::Rename(
            p("Hello World.txt"),
            p("docs/hello renamed with a very long name for more entries.txt"),
        ),
        Step::Rename(p("docs"), p("documents")),
        Step::Overwrite(p("lower.txt"), d(200_000, 30)),
        Step::Overwrite(p("documents/deep/big.bin"), d(5, 31)),
        Step::Remove(p("UPPER.TXT")),
        Step::Remove(p(".hidden")),
    ]);
    Op {
        name: "outside",
        setup: vec![],
        steps,
        heavy: false,
    }
}

/// Writes a tree of every kind of name and operation onto the volumes in
/// `ATLAS_EXFAT_OUTSIDE_DIR` (blank images from `tools/y4/f3-make.sh`, or
/// copies of Windows' reference disks), closes them, and leaves
/// `<name>.expect.json` beside each for `tools/y4/check-linux.sh exfat
/// --expect`. On a disk image the tree goes under `atlas`, beside what is
/// there. Run: `cargo test --lib outside_images -- --ignored`.
#[test]
#[ignore = "writes images for the outside checkers"]
fn outside_images() {
    let dir = std::env::var("ATLAS_EXFAT_OUTSIDE_DIR").expect("ATLAS_EXFAT_OUTSIDE_DIR");
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "img" && e != "vhd") {
            continue;
        }
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        if name.starts_with("cut-") {
            continue;
        }
        let target = volume_of(&path);
        let small = target.len() < 8 << 20;
        let disk = path.extension().is_some_and(|e| e == "vhd");
        let fs = mount_writable(target, WriteOptions::new(3600)).unwrap();
        let under = if disk { "atlas/" } else { "" };
        let op = outside_op(under, if small { 600_000 } else { 3 << 20 });
        let absent: Vec<String> = ["Hello World.txt", "UPPER.TXT", ".hidden", "docs"]
            .iter()
            .map(|n| format!("{under}{n}"))
            .collect();
        op.run(&fs).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        try_mark(&fs, &format!("{under}lower.txt")).unwrap();
        let report = fs.writer().unwrap().check().unwrap();
        assert!(
            report.is_clean() || report.is_crash_safe(),
            "{name}: {report:?}"
        );
        fs.writer().unwrap().close().unwrap();
        drop(fs);
        let report = report_of(&volume_bytes(&path));
        assert!(report.is_clean(), "{name}: {report:?}");
        std::fs::write(
            path.with_extension("expect.json"),
            op.after().expect_json(&name, "exfat", &absent),
        )
        .unwrap();
    }
}

fn volume_bytes(path: &std::path::Path) -> Vec<u8> {
    let t = volume_of(path);
    let mut v = vec![0u8; usize::try_from(t.len()).unwrap()];
    t.read_at(0, &mut v).unwrap();
    v
}

/// For each blank image `cut-*.img` in `ATLAS_EXFAT_OUTSIDE_DIR`, cuts every
/// standard operation in every mode and writes one image for each different
/// kind of leftover found, with the files no cut may touch in its
/// `expect.json`: for `tools/y4/check-linux.sh exfat --replay --expect`.
#[test]
#[ignore = "writes images for the outside checkers"]
fn outside_cuts() {
    let dir = std::path::PathBuf::from(
        std::env::var("ATLAS_EXFAT_OUTSIDE_DIR").expect("ATLAS_EXFAT_OUTSIDE_DIR"),
    );
    let blanks: Vec<_> = std::fs::read_dir(dir.join("cuts"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy().into_owned();
            n.starts_with("cut-") && n.ends_with(".img")
        })
        .collect();
    assert!(!blanks.is_empty(), "no cuts/cut-*.img in {dir:?}");
    for path in blanks {
        let blank = std::fs::read(&path).unwrap();
        let kind = path.file_stem().unwrap().to_string_lossy().into_owned();
        let mut seen = std::collections::BTreeSet::new();
        let mut list = ops::standard(cluster_size(&blank));
        list.retain(|o| !o.heavy);
        list.extend(moving_renames());
        for op in &list {
            let image = prepared(blank.clone(), op);
            let kept = op.before().unchanged(&op.after());
            for mode in MODES {
                let report = run_crash_cuts(
                    mode,
                    &mut || image.clone(),
                    &mut |device: Arc<dyn BlockTarget>| {
                        let fs = mount_writable(device, WriteOptions::default())?;
                        let r = op.run(&fs);
                        let _ = fs.writer().unwrap().close();
                        r
                    },
                    &mut |cut, image| {
                        judge(op, image)?;
                        let mut shape: Vec<String> = report_of(image)
                            .problems
                            .iter()
                            .map(|p| p.message.replace(|c: char| c.is_ascii_digit(), ""))
                            .collect();
                        shape.sort();
                        let what = shape.join(";");
                        let leftovers: Vec<&str> = what
                            .split(';')
                            .filter(|s| !s.contains("dirty") && !s.contains("cleanly"))
                            .collect();
                        if seen.insert(leftovers.join(";")) {
                            let name = format!("{kind}-{}-{mode:?}-{cut}", op.name);
                            ops::dump(&dir.join("cuts"), &name, "exfat", image, &kept, &[])
                                .map_err(|e| e.to_string())?;
                        }
                        Ok(())
                    },
                )
                .unwrap();
                assert!(report.is_clean(), "{kind} {} {mode:?}: {report}", op.name);
            }
        }
    }
}

/// `create-large` and `many-files` cut anywhere. Run:
/// `cargo test --release --lib heavy_ -- --ignored --nocapture`.
#[test]
#[ignore = "minutes of work: run in release"]
fn heavy_operations_survive_a_cut_anywhere() {
    use std::io::Write as _;
    for (cs, clusters) in [(4096u32, 40_000u32), (32768, 6000)] {
        let blank = blank(cs, clusters);
        // 10 000 files of a cluster each do not fit the 32 KiB size: it gets the large file only.
        for op in ops::standard(cluster_size(&blank))
            .into_iter()
            .filter(|o| o.heavy && (cs == 4096 || o.name == "create-large"))
        {
            for mode in MODES {
                let at = std::time::Instant::now();
                let report = cuts(&blank, &op, mode);
                let took = at.elapsed();
                writeln!(
                    std::io::stdout(),
                    "{cs} {} {mode:?}: {report} in {took:?}",
                    op.name
                )
                .unwrap();
                assert!(report.is_clean(), "{cs} {} {mode:?}: {report}", op.name);
            }
        }
    }
}

/// Times a 64 MiB file and 10 000 small files on the image named by
/// `ATLAS_EXFAT_TIME_IMAGE` (a blank exFAT of 128 MiB or more).
#[test]
#[ignore = "a measurement: run in release"]
fn time_the_heavy_writes() {
    use std::io::Write as _;
    let path = std::env::var("ATLAS_EXFAT_TIME_IMAGE").expect("ATLAS_EXFAT_TIME_IMAGE");
    for op in ops::standard(4096).into_iter().filter(|o| o.heavy) {
        let work = format!("{path}.work");
        std::fs::copy(&path, &work).unwrap();
        let target = Arc::new(
            atlas_fs_core::io::file::FileTarget::open(std::path::Path::new(&work)).unwrap(),
        );
        let fs = mount_writable(target, WriteOptions::default()).unwrap();
        let at = std::time::Instant::now();
        op.run(&fs).unwrap();
        fs.writer().unwrap().close().unwrap();
        let took = at.elapsed();
        writeln!(std::io::stdout(), "{}: {took:?}", op.name).unwrap();
        drop(fs);
        std::fs::remove_file(&work).unwrap();
    }
}

#[test]
fn names_that_fold_together_are_one_name() {
    let (_t, fs) = open(blank(4096, 2000));
    let root = fs.root();
    create(&fs, root, "\u{dc}ber.txt", 5, 1);
    let err = fs
        .writer()
        .unwrap()
        .create_file(
            root,
            "\u{fc}BER.TXT",
            &mut Data { len: 1, seed: 1 }.reader(),
            1,
            &NewTimes::default(),
            &mut GO.clone(),
        )
        .unwrap_err();
    assert!(
        matches!(err, atlas_fs_core::error::Error::AlreadyExists { .. }),
        "{err:?}"
    );
    // The reader finds it by either spelling.
    assert!(fs.lookup(root, "\u{fc}ber.txt").unwrap().is_some());
    // A different letter is a different name.
    create(&fs, root, "\u{dc}bex.txt", 5, 1);
}

#[test]
fn volumes_the_writer_does_not_understand_are_refused_before_a_write() {
    let image = blank(4096, 2000);
    let g = crate::boot::parse(&image[..512]).unwrap();
    // A damaged up-case table: its checksum no longer holds.
    let mut bad = image.clone();
    let up = usize::try_from(g.cluster_offset(3).unwrap()).unwrap();
    bad[up + 40] ^= 0x55;
    let target = Arc::new(MemTarget::new(bad.clone()));
    let err = mount_writable(target.clone(), WriteOptions::default())
        .err()
        .unwrap();
    assert!(
        matches!(err, atlas_fs_core::error::Error::ReadOnly { .. }),
        "{err:?}"
    );
    assert_eq!(target.snapshot(), bad, "a refused volume is not touched");
    // TexFAT: two FATs.
    let mut tex = image.clone();
    tex[110] = 2;
    let target = Arc::new(MemTarget::new(tex.clone()));
    assert!(mount_writable(target.clone(), WriteOptions::default()).is_err());
    assert_eq!(target.snapshot(), tex);
    // A medium shorter than the volume.
    let short = image[..image.len() / 2].to_vec();
    assert!(mount_writable(Arc::new(MemTarget::new(short)), WriteOptions::default()).is_err());
}

/// Puts a set for `name` (no clusters) into the root of `image` at `slot`, as another writer might have: the way
/// Windows' own volumes do, it can run across a sector boundary.
fn inject(image: &mut [u8], slot: usize, name: &str) {
    use super::entries::{ATTR_ARCHIVE, FLAG_ALLOC, Fields, Stamp, build_set};
    use super::upcase::{Upcase, small_table};
    let g = crate::boot::parse(&image[..512]).unwrap();
    let root = usize::try_from(g.cluster_offset(g.root_cluster).unwrap()).unwrap();
    let units: Vec<u16> = name.encode_utf16().collect();
    let t = Stamp {
        packed: 0x5d82_a822,
        tenths: 0,
        offset: 0x84,
    };
    let f = Fields {
        attr: ATTR_ARCHIVE,
        created: t,
        modified: t,
        accessed: t,
        flags: FLAG_ALLOC,
        first: 0,
        len: 0,
    };
    let hash = Upcase::parse(&small_table()).unwrap().hash(&units);
    let set = build_set(&units, hash, &f);
    // Free slots before it are deleted entries (0x05), not the end marker (0x00), so the folder reads on to it.
    for i in 0..slot {
        if image[root + i * 32] == 0 {
            image[root + i * 32] = 0x05;
        }
    }
    image[root + slot * 32..root + slot * 32 + set.len()].copy_from_slice(&set);
}

#[test]
fn a_set_that_runs_across_a_sector_is_changed_in_one_write_or_not_at_all() {
    straddle_case(14);
}

#[test]
fn an_overwrite_of_a_set_with_its_primary_in_the_last_slot_of_a_sector_moves_the_set() {
    straddle_case(15);
}

fn straddle_case(slot: usize) {
    // Two name entries: at slot 14 the primary and stream share the sector and the names run into the next one; at slot 15 the primary is the last slot of its sector.
    let name = "a name of twenty-ish.x";
    let mut base = blank(4096, 2000);
    inject(&mut base, slot, name);
    let op = Op {
        name: "edit",
        setup: vec![],
        steps: vec![],
        heavy: false,
    };
    let _ = &op;
    let (t, fs) = open(base.clone());
    fs.writer().unwrap().close().unwrap();
    let image = t.snapshot();
    assert!(report_of(&image).is_clean(), "{:?}", report_of(&image));
    for mode in MODES {
        let report = run_crash_cuts(
            mode,
            &mut || image.clone(),
            &mut |device: Arc<dyn BlockTarget>| {
                let fs = mount_writable(device, WriteOptions::new(0))?;
                let node = fs.lookup(fs.root(), name)?.unwrap();
                let w = fs.writer().unwrap();
                w.set_attributes(node, FileAttributes(FileAttributes::HIDDEN))?;
                w.set_times(
                    node,
                    &SetTimes {
                        modified: Some(Timestamp::from_unix(MARK_TIME, 0)),
                        ..SetTimes::default()
                    },
                )?;
                let data = Data { len: 9000, seed: 4 };
                w.overwrite(
                    node,
                    &mut data.reader(),
                    data.len,
                    &NewTimes::default(),
                    &mut GO.clone(),
                )?;
                w.close()
            },
            &mut |cut, image| {
                let report = report_of(image);
                if let Some(dir) = std::env::var_os("ATLAS_EXFAT_STRADDLE_DIR")
                    && report
                        .problems
                        .iter()
                        .any(|p| p.message.contains("listed twice"))
                {
                    let _ = std::fs::write(
                        std::path::Path::new(&dir)
                            .join(format!("straddle-{slot}-{mode:?}-{cut:?}.img")),
                        image,
                    );
                }
                if !report.is_crash_safe() {
                    return Err(format!("damage: {:?}", report.problems));
                }
                let fs = crate::mount(Arc::new(MemSource::new(image.to_vec())))
                    .map_err(|e| e.to_string())?;
                let node = fs
                    .lookup(fs.root(), name)
                    .map_err(|e| e.to_string())?
                    .ok_or("the file is gone")?;
                let got = read(&fs, node);
                if !got.is_empty() && got != (Data { len: 9000, seed: 4 }).bytes() {
                    return Err("neither the old contents nor the new".into());
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(report.is_clean(), "{mode:?}: {report}");
    }
    // Without a cut: the overwrite lands whichever slot the primary is in, the image is clean, the file reads back
    // and the folder lists it once.
    let (t, fs) = open(base);
    let node = fs.lookup(fs.root(), name).unwrap().unwrap();
    let w = fs.writer().unwrap();
    let data = Data { len: 9000, seed: 4 };
    w.overwrite(
        node,
        &mut data.reader(),
        data.len,
        &NewTimes::default(),
        &mut GO.clone(),
    )
    .unwrap();
    w.close().unwrap();
    let image = t.snapshot();
    assert!(report_of(&image).is_clean(), "{:?}", report_of(&image));
    let fs = crate::mount(Arc::new(MemSource::new(image))).unwrap();
    assert_eq!(
        names(&fs, fs.root())
            .iter()
            .filter(|n| n.as_str() == name)
            .count(),
        1
    );
    let node = fs.lookup(fs.root(), name).unwrap().unwrap();
    assert!(read(&fs, node) == data.bytes(), "the new contents");
}

/// Overwrites every file of Windows' reference disks (the paths in `<name>.paths.txt` beside the copy, one per
/// line) with new content of another length, so the sets Windows laid out across a sector boundary are changed in
/// place or relocated, and writes `<name>.overwrites.tsv` (path, size, sha256) for `tools/y4/f3-reloc.py`.
/// Run: `ATLAS_EXFAT_OUTSIDE_DIR=<dir with reloc-*.vhd> cargo test --lib outside_overwrites -- --ignored`.
#[test]
#[ignore = "writes images for the outside checkers"]
fn outside_overwrites() {
    let dir = std::env::var("ATLAS_EXFAT_OUTSIDE_DIR").expect("ATLAS_EXFAT_OUTSIDE_DIR");
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "vhd")
            || !path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("reloc-")
        {
            continue;
        }
        let paths = std::fs::read_to_string(path.with_extension("paths.txt")).unwrap();
        let fs = mount_writable(volume_of(&path), WriteOptions::new(3600)).unwrap();
        let mut out = String::new();
        for (i, p) in paths.lines().filter(|l| !l.is_empty()).enumerate() {
            let node = ops::find(&fs, p).unwrap_or_else(|e| panic!("{p}: {e:?}"));
            let i = i as u64;
            let data = Data {
                len: 300 + i * 1111 % 9000,
                seed: 500 + i,
            };
            fs.writer()
                .unwrap()
                .overwrite(
                    node,
                    &mut data.reader(),
                    data.len,
                    &NewTimes::default(),
                    &mut GO.clone(),
                )
                .unwrap_or_else(|e| panic!("{p}: {e:?}"));
            out.push_str(&format!("{p}\t{}\t{}\n", data.len, data.sha256()));
        }
        let report = fs.writer().unwrap().check().unwrap();
        assert!(report.is_clean() || report.is_crash_safe(), "{report:?}");
        fs.writer().unwrap().close().unwrap();
        drop(fs);
        assert!(report_of(&volume_bytes(&path)).is_clean());
        std::fs::write(path.with_extension("overwrites.tsv"), out).unwrap();
    }
}

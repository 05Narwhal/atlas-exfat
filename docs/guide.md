## Opening a volume

[`mount`] opens an exFAT volume and returns an [`ExFat`]. It only reads.

The source is the volume itself: an SD card partition, a USB drive partition or an image of one. To find partitions in a whole disk image, read its partition table with `atlas-partition` first. FAT12, FAT16 and FAT32 are a different format; use `atlas-fat`.

```rust,no_run
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::fs::FileSystem;
use atlas_fs_core::io::file::FileSource;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let source = Arc::new(FileSource::open(Path::new("volume.img"))?);
let volume = atlas_exfat::mount(source)?;
let info = volume.info();
println!("{}, {:?} free", info.name, info.free_bytes);
# Ok(())
# }
```

Opening checks the boot sector and loads the first FAT.

| Question | Call |
|---|---|
| The volume serial number (`1234-ABCD`) | `volume_uuid` |
| Would a write mount accept the volume? | `health` |
| A marker that changes when the volume does | `identity` |

`identity` is a cheap best effort for a saved search index. It can miss a file rewritten in place in a subfolder.

## Reading files and folders

[`ExFat`] implements [`FileSystem`](atlas_fs_core::fs::FileSystem). Folders are read in batches. A file's content is a [`BlockSource`](atlas_fs_core::io::block::BlockSource) you read at any offset.

```rust,no_run
use atlas_fs_core::error::Result;
use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem, NodeKind, Stream};
use atlas_fs_core::io::block::BlockSource;

fn print_root(fs: &dyn FileSystem) -> Result<()> {
    let mut listing = fs.read_dir(fs.root())?;
    let mut batch = DirBatch::new();
    loop {
        batch.clear();
        let progress = listing.next_batch(&mut batch, 256)?;
        for entry in batch.iter() {
            println!("{} {:?}", entry.name, entry.size);
            if entry.kind == NodeKind::File {
                let content = fs.open(entry.node, Stream::Data)?;
                let mut head = vec![0; content.len().min(16) as usize];
                content.read_at(0, &mut head)?;
            }
        }
        if progress == DirProgress::Done {
            return Ok(());
        }
    }
}
```

`extents` says where a file's clusters are, and `allocation_map` gives a map of used space.

### How files are stored

A file is either one contiguous run of clusters or a chain in the FAT; both read the same way. A file can be longer than the data written to it, and the part after the written data reads as zeros.

### Names, dates and attributes

Names are UTF-16, up to 255 units, and `lookup` ignores case. exFAT records a UTC offset beside each time, so the dates are absolute when the writer of the volume set it. The read-only, hidden, system and archive bits are in the metadata.

### Damaged volumes

Cluster chains are followed by a bounded walker that detects loops, and a directory is capped at [`MAX_DIR_BYTES`], so a broken volume is an error, never a hang.

## Writing

[`write::mount_writable`] takes a [`BlockTarget`](atlas_fs_core::io::block::BlockTarget) and returns an [`ExFatWrite`](write::ExFatWrite), which implements [`FileSystem`](atlas_fs_core::fs::FileSystem) and [`FileSystemWrite`](atlas_fs_core::fs::FileSystemWrite).

```rust,no_run
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

use atlas_exfat::write::{WriteOptions, mount_writable};
use atlas_fs_core::fs::{FileSystem, FileSystemWrite, NewTimes};
use atlas_fs_core::io::file::FileTarget;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let target = Arc::new(FileTarget::open(Path::new("volume.img"))?);
// Seconds to add to UTC for the local time: UTC+1 here.
let volume = mount_writable(target, WriteOptions::new(3600))?;

let times = NewTimes::default();
let folder = volume.create_dir(volume.root(), "Photos", &times)?;
let text = b"Hello from atlas-exfat\r\n";
volume.create_file(folder, "Read me.txt", &mut &text[..], text.len() as u64, &times, &mut |_| {
    ControlFlow::Continue(())
})?;
volume.close()?;
# Ok(())
# }
```

**Always call `close`.** While mounted for writing, the volume is flagged `VolumeDirty`; `close` clears the flag and writes the used percentage.

### Operations

| Operation | Call | Notes |
|---|---|---|
| New folder | `create_dir` | |
| New file | `create_file` | |
| Replace a file's content | `overwrite` | the new data goes to free clusters first |
| Rename and move | `rename` | a moved item can get a new node id |
| Remove | `remove` | a folder must be empty |
| Change dates | `set_times` | |
| Change attributes | `set_attributes` | read-only, hidden, system, archive |
| Would this name be accepted? | `check_name` | |
| What is allowed on this item? | `write_support` | |
| Check the mounted volume | `check` | |

A name cannot hold control characters or `" * / : < > ? \ |`, or end with a space or a period.

### Power cuts

exFAT has no journal. Writes are ordered so that a cut leaves only what a checker repairs without losing a file: clusters are marked used before data is written, data goes before the folder entry, and the entry appears in one sector write.

### What is refused

Ask before offering to write with [`write::write_check`]; it only reads. A mount is refused with `Error::ReadOnly` when the volume:

- was not removed cleanly, or has a medium failure noted;
- is TexFAT (two FATs);
- has a damaged up-case table;
- is shorter on the medium than its boot sector says;
- is damaged: a broken chain, two files in one cluster, a wrong entry checksum (the whole volume is checked first).

Some single changes are refused because one write could not make them safely: changing or growing an entry that straddles a sector boundary (copy the item to a new name instead), and growing a folder past 256 MiB.

### Inside BitLocker To Go

An exFAT volume inside BitLocker To Go holds BitLocker's own metadata in files. Pass those byte ranges to [`WriteOptions::under_bitlocker`](write::WriteOptions::under_bitlocker), and the writer never allocates them. `atlas-bitlocker` does the unlocking.

## Checking and repair

[`write::check()`] reads the whole volume and never writes. It verifies the boot region checksum, the up-case table, every folder and entry set, every cluster chain, and the allocation bitmap.

```rust,no_run
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::io::file::FileSource;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let source = Arc::new(FileSource::open(Path::new("volume.img"))?);
let report = atlas_exfat::write::check(source)?;
for problem in &report.problems {
    println!("{:?}: {}", problem.kind, problem.message);
}
# Ok(())
# }
```

Each problem is one of two kinds:

- **Leftover**: what a cut-off write can leave and a checker puts right without losing data, such as a cluster marked used that nothing owns.
- **Damage**: everything else.

### Repair inside a write

There is no separate repair command. Give a writable mount a [`RepairJournal`](atlas_fs_core::repair::RepairJournal) with [`WriteOptions::with_repair`](write::WriteOptions::with_repair), and the first change also:

- frees clusters that nothing owns, and zeroes their FAT links;
- marks used the clusters that files own but the bitmap has free.

The journal keeps the old bytes first; it does not keep the data in a freed cluster. Without a journal nothing is repaired, and a volume with a file's cluster marked free is refused.

## Safety and limits

- **No `unsafe`.** The crate forbids it.
- **On-disk bytes are hostile.** Every length, offset and count read from a disk is checked before use. Damage is an error, never a panic, and no walk is unbounded.
- **Writing is explicit.** [`mount`] never writes; only [`write::mount_writable`] does.
- **Verified.** Reading and writing are checked on volumes made by real tools, judged by `fsck.exfat` and Windows `chkdsk`. Repair inside a write is checked with `fsck.exfat` on generated images only.
- **Not supported.** TexFAT transactions.
- **Fuzzed.** The reader and writer have `cargo-fuzz` targets in `fuzz/`.

[`CAPABILITIES`] is the same information as data: each feature, read and write, and how it is known.

The [`boot`], [`dir`] and [`table`] modules expose the on-disk layer. The cluster chain walker is shared with `atlas-fat`.

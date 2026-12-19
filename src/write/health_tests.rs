// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The volume's own account of itself (`health`, `identity`, `volume_uuid`) against what the
//! write mount then does: a verdict that says refused must be a refusal, and one that says
//! allowed must mount.

use std::sync::Arc;

use atlas_fs_core::error::Error;
use atlas_fs_core::fs::{FileSystem, HealthFlag, NewTimes, VolumeHealth, VolumeUuid, WriteVerdict};
use atlas_fs_core::io::block::{MemSource, MemTarget};
use atlas_fs_core::testkit::ops::Data;

use super::{WriteOptions, mount_writable, write_check};
use crate::boot::{self, FLAG_MEDIA_FAILURE, FLAG_VOLUME_DIRTY, VOLUME_FLAGS_AT};
use crate::test_volume::{blank, standard};

fn images() -> Vec<Vec<u8>> {
    vec![blank(512, 6000), blank(4096, 2000), blank(32_768, 300)]
}

fn read_mount(image: &[u8]) -> crate::ExFat {
    crate::mount(Arc::new(MemSource::new(image.to_vec()))).expect("mount")
}

fn write_mount(image: Vec<u8>) -> Result<super::ExFatWrite, Error> {
    mount_writable(Arc::new(MemTarget::new(image)), WriteOptions::default())
}

fn flags(image: &[u8]) -> u16 {
    let at = usize::try_from(VOLUME_FLAGS_AT).unwrap();
    u16::from_le_bytes([image[at], image[at + 1]])
}

fn set_flags(image: &mut [u8], value: u16) {
    let at = usize::try_from(VOLUME_FLAGS_AT).unwrap();
    image[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn cut_short(image: &mut Vec<u8>) {
    let geo = boot::parse(&image[..512]).unwrap();
    image.truncate(usize::try_from(geo.heap_offset + 8 * u64::from(geo.cluster_size)).unwrap());
}

fn refused(image: &[u8], flag: HealthFlag) {
    let health = read_mount(image).health();
    assert_eq!(health.write, WriteVerdict::Refused(flag), "{health:?}");
    assert!(health.flags.contains(&flag), "{health:?}");
    // The write mount does what health said, and so does the preflight, in the same words.
    let mount = write_mount(image.to_vec())
        .err()
        .expect("the mount refuses");
    assert!(matches!(mount, Error::ReadOnly { .. }), "{mount:?}");
    let check =
        write_check(Arc::new(MemSource::new(image.to_vec()))).expect_err("the preflight refuses");
    assert!(matches!(check, Error::ReadOnly { .. }), "{check:?}");
    assert_eq!(check.to_string(), mount.to_string());
}

#[test]
fn a_clean_volume_is_allowed_and_mounts() {
    for image in images() {
        assert_eq!(read_mount(&image).health(), VolumeHealth::clean());
        let fs = write_mount(image).expect("a clean volume mounts");
        assert_eq!(fs.health(), VolumeHealth::clean());
    }
}

#[test]
fn a_volume_left_dirty_is_refused_as_dirty() {
    for mut image in images() {
        let now = flags(&image);
        set_flags(&mut image, now | FLAG_VOLUME_DIRTY);
        refused(&image, HealthFlag::Dirty);
    }
}

#[test]
fn a_medium_failure_noted_is_refused_as_errors_recorded() {
    for mut image in images() {
        let now = flags(&image);
        set_flags(&mut image, now | FLAG_MEDIA_FAILURE);
        refused(&image, HealthFlag::ErrorsRecorded);
    }
}

#[test]
fn texfat_and_an_active_second_fat_are_refused_as_a_feature_not_written() {
    let mut texfat = blank(512, 6000);
    texfat[110] = 2;
    refused(&texfat, HealthFlag::ReadOnlyFeature);
    let mut second = blank(512, 6000);
    let now = flags(&second);
    set_flags(&mut second, now | 1);
    refused(&second, HealthFlag::ReadOnlyFeature);
}

#[test]
fn a_medium_shorter_than_the_volume_is_refused_as_damaged() {
    for mut image in images() {
        cut_short(&mut image);
        refused(&image, HealthFlag::ErrorsRecorded);
    }
}

#[test]
fn what_the_mount_checks_first_is_the_verdict() {
    // A short medium and a dirty mark: the mount names the first it checks, and so does health.
    let mut image = blank(512, 6000);
    set_flags(&mut image, FLAG_VOLUME_DIRTY | FLAG_MEDIA_FAILURE);
    cut_short(&mut image);
    let health = read_mount(&image).health();
    assert_eq!(
        health.write,
        WriteVerdict::Refused(HealthFlag::ErrorsRecorded)
    );
    assert!(health.flags.contains(&HealthFlag::Dirty), "{health:?}");
    let error = write_mount(image).err().unwrap();
    assert!(
        error.to_string().contains("shorter than the volume"),
        "{error}"
    );
}

#[test]
fn the_serial_is_the_volume_uuid() {
    for image in images() {
        let fs = read_mount(&image);
        let serial = boot::parse(&image[..512]).unwrap().serial;
        assert_eq!(fs.volume_uuid(), Some(VolumeUuid::Serial32(serial)));
    }
    let fs = read_mount(&blank(512, 6000));
    assert_eq!(fs.volume_uuid().unwrap().to_string(), "4242-4242");
    let writer = write_mount(blank(512, 6000)).unwrap();
    assert_eq!(
        writer.volume_uuid(),
        Some(VolumeUuid::Serial32(0x4242_4242))
    );
}

#[test]
fn the_capability_description_is_the_crates() {
    let fs = read_mount(&blank(512, 6000));
    assert_eq!(fs.capabilities().unwrap().id, "exfat");
    let writer = write_mount(blank(512, 6000)).unwrap();
    assert_eq!(writer.capabilities().unwrap().id, "exfat");
}

#[test]
fn identity_names_the_volume_and_follows_its_content() {
    for image in images() {
        let first = read_mount(&image).identity().expect("an identity");
        assert_eq!(read_mount(&image).identity(), Some(first), "stable");

        // Mounting for writing and closing, with no change: the dirty mark is not content.
        let target = Arc::new(MemTarget::new(image.clone()));
        let fs = mount_writable(target.clone(), WriteOptions::default()).unwrap();
        assert_eq!(fs.identity(), Some(first), "mounted");
        fs.writer().unwrap().close().unwrap();
        assert_eq!(
            read_mount(&target.snapshot()).identity(),
            Some(first),
            "closed again"
        );

        // A file: the same volume, a different state, seen by both mounts.
        let fs = mount_writable(target.clone(), WriteOptions::default()).unwrap();
        let data = Data { len: 7000, seed: 4 };
        fs.writer()
            .unwrap()
            .create_file(
                fs.root(),
                "new.bin",
                &mut data.reader(),
                data.len,
                &NewTimes::default(),
                &mut |_| std::ops::ControlFlow::Continue(()),
            )
            .unwrap();
        let live = fs.identity().unwrap();
        fs.writer().unwrap().close().unwrap();
        let after = read_mount(&target.snapshot()).identity().unwrap();
        assert_eq!(live.id, first.id);
        assert_eq!(after.id, first.id);
        assert_ne!(after.change, first.change, "the file moved the marker");
        assert_eq!(live.change, after.change, "the mount saw the same");
    }
}

#[test]
fn another_volume_has_another_id() {
    let image = blank(512, 6000);
    let mut other = image.clone();
    other[100] ^= 0xFF;
    assert_ne!(
        read_mount(&image).identity().unwrap().id,
        read_mount(&other).identity().unwrap().id
    );
}

#[test]
fn a_change_in_the_root_folder_alone_moves_the_marker() {
    let image = standard().image;
    let geo = boot::parse(&image[..512]).unwrap();
    let before = read_mount(&image).identity().unwrap();
    // A byte of a set rewritten in place: the bitmap does not change, the root folder does.
    let mut edited = image.clone();
    let root = usize::try_from(geo.cluster_offset(geo.root_cluster).unwrap()).unwrap();
    edited[root + 3 * 32 + 8] ^= 0x55;
    assert_ne!(
        read_mount(&edited).identity().unwrap().change,
        before.change
    );
}

// SPDX-License-Identifier: MIT OR Apache-2.0

//! Absorbing a cursor's damage checkpoints into the wrong index (#496): a cursor made from a
//! complete index (it records no checkpoints) that read past an unreadable sector holds
//! damage checkpoints. An index of another area, image size or interval refuses it, with
//! itself (its image included) and the cursor unchanged, so that the index the cursor
//! belongs to still takes the record. Small enough for Miri.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::io::{Cursor, Read, Seek};

use common::{AUDIO_LSN, PFrame, Spec, TrackSpec, pack};
use scarletbook::{
    AreaIndex, CursorOptions, Disc, Error, FrameSpan, IndexOptions, Slot, TrackCursor, TrackFrame,
};

const SLOT: Slot = Slot::TwoChannel;

/// A 2-channel disc of 16 DST frames of 300 to 1200 bytes, one track.
fn image() -> Vec<u8> {
    let n = 16;
    let frames: Vec<PFrame> = (0..n)
        .map(|number| PFrame {
            number,
            dst: true,
            data: (0..300 + (number as usize * 977) % 900).map(|i| (i as u32 ^ number) as u8).collect(),
        })
        .collect();
    Spec { channels: 2, playtime: n, tracks: vec![TrackSpec { start: 0, duration: n }], audio: pack(&frames) }
        .build()
}

/// The sector marked unreadable: the area's second, before every checkpoint.
const MARK: u64 = (AUDIO_LSN + 1) as u64;

/// A complete index of interval `k`, built before any sector is marked, that keeps no seek
/// hints: its cursors' only news for an index is their damage checkpoints (a cursor's hints
/// are refused as #476 made them).
fn complete<R: Read + Seek>(disc: &mut Disc<R>, k: u32) -> AreaIndex {
    let area = disc.toc().areas[0].clone();
    let mut index =
        AreaIndex::new(&area, disc.toc().sectors, IndexOptions::new().with_interval(k).with_hints(0, 0))
            .unwrap();
    while !index.extend(disc.image_mut(), 64).unwrap() {}
    index
}

/// The frames of the second half of the area, read to the end with a cursor made from
/// `index`, and the cursor.
fn read<R: Read + Seek>(disc: &mut Disc<R>, index: &AreaIndex) -> (Vec<TrackFrame>, TrackCursor) {
    let area = disc.toc().areas[0].clone();
    let playtime = area.playtime_frames();
    let c = TrackCursor::open_range(
        &area,
        playtime / 2,
        playtime,
        disc.toc().sectors,
        CursorOptions::new().with_index(index),
    )
    .unwrap();
    let mut it = disc.read_frames(c);
    let frames = it.by_ref().map(Result::unwrap).collect();
    (frames, it.into_cursor())
}

/// Whether `index` holds a damage record (flags bit 2 of its saved form, #441).
fn damaged(index: &AreaIndex) -> bool {
    index.to_bytes()[14] & 4 != 0
}

/// The sequence of #496: an index of the same area with interval 2 refuses the cursor of a
/// complete interval-4 index, and the interval-4 index then takes its damage record.
#[test]
fn another_interval_refuses_damage_checkpoints() {
    let mut disc = Disc::open(Cursor::new(image())).unwrap();
    let mut four = complete(&mut disc, 4);
    disc.unreadable_sectors().insert(MARK, 1);
    let (_, mut c) = read(&mut disc, &four);
    let area = disc.toc().areas[0].clone();
    let mut two = AreaIndex::new(&area, disc.toc().sectors, IndexOptions::new().with_interval(2)).unwrap();
    let before = two.to_bytes();
    assert!(matches!(two.absorb(&mut c), Err(Error::InvalidArgument(_))));
    assert_eq!(two.to_bytes(), before, "unchanged");
    assert!(!damaged(&four));
    four.absorb(&mut c).unwrap();
    assert!(damaged(&four), "the record is the cursor's own index's");
}

/// An index of another area (here: the multichannel slot) refuses the cursor too.
#[test]
fn another_area_refuses_damage_checkpoints() {
    let mut disc = Disc::open(Cursor::new(image())).unwrap();
    let mut four = complete(&mut disc, 4);
    disc.unreadable_sectors().insert(MARK, 1);
    let (_, mut c) = read(&mut disc, &four);
    let mut other = disc.toc().areas[0].clone();
    other.slot = Slot::Multichannel;
    let mut wrong = AreaIndex::new(&other, disc.toc().sectors, IndexOptions::new().with_interval(4)).unwrap();
    let before = wrong.to_bytes();
    assert!(matches!(wrong.absorb(&mut c), Err(Error::InvalidArgument(_))));
    assert_eq!(wrong.to_bytes(), before, "unchanged");
    four.absorb(&mut c).unwrap();
    assert!(damaged(&four));
}

/// A refused cursor does not tie an index of no image yet to the cursor's image: the
/// index's own cursors, of another image, are still taken.
#[test]
fn a_refused_cursor_leaves_the_index_without_an_image() {
    let bytes = image();
    let mut disc = Disc::open(Cursor::new(bytes.clone())).unwrap();
    let four = complete(&mut disc, 4);
    disc.unreadable_sectors().insert(MARK, 1);
    let (_, mut c) = read(&mut disc, &four);
    let area = disc.toc().areas[0].clone();
    let mut two = AreaIndex::new(&area, disc.toc().sectors, IndexOptions::new().with_interval(2)).unwrap();
    assert!(matches!(two.absorb(&mut c), Err(Error::InvalidArgument(_))));
    // Another image of the same bytes: the index is of none yet, so it takes its cursor.
    let mut another = Disc::open(Cursor::new(bytes)).unwrap();
    let frontier = two.frontier();
    let (_, mut own) = read(&mut another, &two);
    two.absorb(&mut own).unwrap();
    assert!(two.frontier() > frontier);
}

/// A cursor with nothing to take (made from a complete index, no unreadable sector met)
/// is absorbed into an index of another interval as before: `Ok`, nothing taken.
#[test]
fn a_cursor_with_nothing_to_take_is_absorbed_anywhere() {
    let mut disc = Disc::open(Cursor::new(image())).unwrap();
    let four = complete(&mut disc, 4);
    let (_, mut c) = read(&mut disc, &four);
    let area = disc.toc().areas[0].clone();
    let mut two = AreaIndex::new(&area, disc.toc().sectors, IndexOptions::new().with_interval(2)).unwrap();
    let before = two.to_bytes();
    two.absorb(&mut c).unwrap();
    assert_eq!(two.to_bytes(), before);
}

/// The disc's own index (#496 review): replaced by one of another interval while a cursor
/// of the complete one it replaced is out, it takes nothing from that cursor's damage
/// checkpoints, reports no error, and the frames are those of a plain read, as before.
#[test]
fn the_discs_replaced_index_takes_no_foreign_damage() {
    let bytes = image();
    let mut disc = Disc::open(Cursor::new(bytes.clone())).unwrap();
    disc.enable_seek_index(SLOT, IndexOptions::new().with_interval(4)).unwrap();
    while !disc.extend_seek_index(SLOT, 64).unwrap() {}
    let playtime = disc.toc().areas[0].playtime_frames();
    let c = disc.frames_cursor(SLOT, FrameSpan::Range(playtime / 2, playtime), CursorOptions::new()).unwrap();
    let area = disc.toc().areas[0].clone();
    let n = disc.toc().sectors;
    disc.set_seek_index(SLOT, AreaIndex::new(&area, n, IndexOptions::new().with_interval(2)).unwrap())
        .unwrap();
    disc.unreadable_sectors().insert(MARK, 1);
    let mut it = disc.read_frames(c);
    let got: Vec<TrackFrame> = it.by_ref().map(Result::unwrap).collect();
    drop(it);
    assert!(!damaged(&disc.seek_index(SLOT).unwrap()));
    let mut plain = Disc::open(Cursor::new(bytes)).unwrap();
    plain.unreadable_sectors().insert(MARK, 1);
    let c =
        plain.frames_cursor(SLOT, FrameSpan::Range(playtime / 2, playtime), CursorOptions::new()).unwrap();
    let want: Vec<TrackFrame> = plain.read_frames(c).map(Result::unwrap).collect();
    assert_eq!(got, want);
}

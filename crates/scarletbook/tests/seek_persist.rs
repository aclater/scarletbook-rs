// SPDX-License-Identifier: MIT OR Apache-2.0

//! Saved seek indexes (issue #68): saving and loading, merging, and the checks that keep a
//! stale, foreign or hostile index from doing harm.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;
mod harness;

use std::io::Cursor;

use common::{PFrame, Spec, TrackSpec, pack};
use proptest::prelude::*;
use scarletbook::{
    AreaIndex, CursorOptions, Disc, Error, FrameSpan, IndexOptions, ResumedFrom, Slot, TrackCursor,
    TrackFrame,
};

fn config() -> ProptestConfig {
    if cfg!(miri) {
        ProptestConfig { cases: 2, failure_persistence: None, ..ProptestConfig::default() }
    } else {
        let cases = std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(128);
        ProptestConfig { cases, ..ProptestConfig::default() }
    }
}

/// A disc of DST frames numbered from 0, `fill` mixed into their bytes, with a gap in the
/// numbers so that some positions are missing.
fn disc(frames: u32, fill: u8) -> (Disc<Cursor<Vec<u8>>>, u32) {
    let fs: Vec<PFrame> = (0..frames)
        .filter(|n| n % 11 != 5)
        .map(|n| PFrame { number: n, dst: true, data: vec![n as u8 ^ fill; 1500 + (n as usize * 97) % 3000] })
        .collect();
    let spec = Spec {
        channels: 2,
        playtime: frames,
        tracks: vec![TrackSpec { start: 0, duration: 1 }],
        audio: pack(&fs),
    };
    (Disc::open(Cursor::new(spec.build())).unwrap(), frames)
}

fn complete(disc: &mut Disc<Cursor<Vec<u8>>>, interval: u32) -> AreaIndex {
    let area = disc.toc().areas[0].clone();
    let n = disc.toc().sectors;
    let mut index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(interval)).unwrap();
    while !index.extend(disc.image_mut(), 7).unwrap() {}
    index
}

fn frames(disc: &mut Disc<Cursor<Vec<u8>>>, cursor: TrackCursor) -> (Vec<TrackFrame>, TrackCursor) {
    let mut it = disc.read_frames(cursor);
    let v = it.by_ref().map(Result::unwrap).collect();
    (v, it.into_cursor())
}

fn straight(disc: &mut Disc<Cursor<Vec<u8>>>, first: u32, end: u32) -> Vec<TrackFrame> {
    let c = disc.frames_cursor(Slot::TwoChannel, FrameSpan::Range(first, end), CursorOptions::new()).unwrap();
    frames(disc, c).0
}

#[test]
#[cfg_attr(miri, ignore = "reads a few hundred sectors")]
fn saved_index_round_trips_and_reads_alike() {
    let (mut d, p) = disc(200, 0);
    let area = d.toc().areas[0].clone();
    let n = d.toc().sectors;
    for k in [1, 5, 64] {
        let index = complete(&mut d, k);
        let bytes = index.to_bytes();
        let loaded = AreaIndex::from_bytes(&area, n, &bytes, usize::MAX).unwrap();
        assert_eq!(loaded, index);
        assert_eq!(loaded.to_bytes(), bytes);
        for first in [0, 17, 100, 199] {
            let c = TrackCursor::open_range(&area, first, p, n, CursorOptions::new().with_index(&loaded))
                .unwrap();
            assert_eq!(frames(&mut d, c).0, straight(&mut d, first, p), "K {k}, first {first}");
        }
        // Every truncation is refused.
        for len in 0..bytes.len() {
            assert!(AreaIndex::from_bytes(&area, n, &bytes[..len], usize::MAX).is_err(), "{len}");
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "reads a few hundred sectors")]
fn an_index_of_another_area_or_image_is_refused() {
    let (mut d, _) = disc(100, 0);
    let area = d.toc().areas[0].clone();
    let n = d.toc().sectors;
    let bytes = complete(&mut d, 8).to_bytes();
    assert!(matches!(
        AreaIndex::from_bytes(&area, n + 1, &bytes, usize::MAX),
        Err(Error::InvalidArgument(_))
    ));
    let mut other = area.clone();
    other.slot = Slot::Multichannel;
    assert!(matches!(AreaIndex::from_bytes(&other, n, &bytes, usize::MAX), Err(Error::InvalidArgument(_))));
    other = area.clone();
    other.channel_count = 6;
    assert!(matches!(AreaIndex::from_bytes(&other, n, &bytes, usize::MAX), Err(Error::InvalidArgument(_))));
}

/// An index of another image with the same key: the digest at the checkpoint differs, the
/// cursor discards the index and scans from the first sector, with the same result.
#[test]
#[cfg_attr(miri, ignore = "reads a few hundred sectors")]
fn a_stale_index_is_discarded() {
    let (mut a, p) = disc(200, 0);
    let (mut b, _) = disc(200, 0x5A);
    let area = b.toc().areas[0].clone();
    let n = b.toc().sectors;
    assert_eq!((area.clone(), n), (a.toc().areas[0].clone(), a.toc().sectors), "same key");
    let mut index = complete(&mut a, 16);
    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = std::sync::Arc::clone(&lines);
    b.set_log(scarletbook::log::Log::new(scarletbook::log::Level::Warn, move |_, m| {
        sink.lock().unwrap().push(m.to_string());
    }));
    for first in [30, 150] {
        let c = TrackCursor::open_range(&area, first, p, n, CursorOptions::new().with_index(&index)).unwrap();
        let (got, mut c) = frames(&mut b, c);
        assert!(matches!(c.resumed_from(), ResumedFrom::Discarded { .. }), "{:?}", c.resumed_from());
        assert_eq!(got, straight(&mut b, first, p));
        // A discarded cursor records nothing.
        let before = index.clone();
        index.absorb(&mut c).unwrap();
        assert_eq!(index, before);
    }
    assert!(lines.lock().unwrap().iter().any(|l| l.contains("seek index does not match the image")));
    // Extending it is refused, not looped on.
    let mut partial = AreaIndex::new(&area, n, IndexOptions::new().with_interval(16)).unwrap();
    partial.extend(a.image_mut(), 40).unwrap();
    assert!(matches!(partial.extend(b.image_mut(), 40), Err(Error::InvalidArgument(_))));
}

#[test]
#[cfg_attr(miri, ignore = "reads a few hundred sectors")]
fn merging_partial_indexes_gives_the_complete_one() {
    let (mut d, _) = disc(200, 0);
    let area = d.toc().areas[0].clone();
    let n = d.toc().sectors;
    let full = complete(&mut d, 8);
    let options = IndexOptions::new().with_interval(8);
    let mut short = AreaIndex::new(&area, n, options).unwrap();
    short.extend(d.image_mut(), 30).unwrap();
    let mut long = short.clone();
    long.extend(d.image_mut(), 100).unwrap();
    // Either way round, and with the complete one.
    let mut x = short.clone();
    x.merge(&long).unwrap();
    assert_eq!(x, long);
    let mut y = long.clone();
    y.merge(&short).unwrap();
    assert_eq!(y, long);
    x.merge(&full).unwrap();
    assert_eq!(x, full);
    // Another interval, or another image's index, is refused and changes nothing.
    let other = AreaIndex::new(&area, n, IndexOptions::new().with_interval(4)).unwrap();
    assert!(x.merge(&other).is_err());
    let (mut e, _) = disc(200, 0x33);
    let foreign = complete(&mut e, 8);
    let mut z = short.clone();
    assert!(z.merge(&foreign).is_err());
    assert_eq!(z, short);
}

proptest! {
    #![proptest_config(config())]

    /// Any bytes, and any change to a valid index's bytes (with or without a fixed
    /// checksum), give an error or an index that saves to the same bytes; never a panic.
    #[test]
    #[cfg_attr(miri, ignore = "reads sectors for every case")]
    fn hostile_index_bytes(
        flips in proptest::collection::vec((any::<proptest::sample::Index>(), any::<u8>()), 1..6),
        seed in 0usize..4,
        cut in proptest::option::of(any::<proptest::sample::Index>()),
        noise in proptest::collection::vec(any::<u8>(), 0..400),
    ) {
        let seeds = harness::seek_index_seeds();
        let mut bytes = seeds[seed % seeds.len()].clone();
        for (at, x) in flips {
            let i = at.index(bytes.len());
            bytes[i] ^= x;
        }
        if let Some(c) = cut {
            bytes.truncate(c.index(bytes.len() + 1));
        }
        harness::seek_index(&bytes);
        harness::seek_index(&noise);
    }
}

/// The seeds of the fuzz target load, and the harness accepts them.
#[test]
#[cfg_attr(miri, ignore = "reads sectors")]
fn harness_seeds() {
    for seed in harness::seek_index_seeds() {
        harness::seek_index(&seed);
    }
}

/// Small enough for Miri: save, load and read through a loaded index.
#[test]
fn small_round_trip() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let mut index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(16)).unwrap();
    while !index.extend(&mut image, 64).unwrap() {}
    let loaded = AreaIndex::from_bytes(&area, n, &index.to_bytes(), usize::MAX).unwrap();
    assert_eq!(loaded, index);
    // Frame 4 starts at sector 16, where `a` is 3 (frame 3 is delivered there).
    let mut c = TrackCursor::open_range(&area, 4, 5, n, CursorOptions::new().with_index(&loaded)).unwrap();
    let f = c.next_frame(&mut image).unwrap().unwrap();
    assert_eq!(f.number, 4);
    assert!(matches!(f.content, scarletbook::FrameContent::Dst(_)), "{f:?}");
    assert!(matches!(c.resumed_from(), ResumedFrom::Checkpoint { lsn: 16, .. }), "{:?}", c.resumed_from());
}

/// Small enough for Miri: the frames `first..end` of `area` through a cursor made with
/// `options`, read from `image`.
fn small_read(
    image: &mut scarletbook::Image<Cursor<Vec<u8>>>,
    area: &scarletbook::Area,
    (first, end): (u32, u32),
    options: CursorOptions<'_>,
) -> TrackCursor {
    let mut c = TrackCursor::open_range(area, first, end, image.sector_count(), options).unwrap();
    while let Some(f) = c.next_frame(image) {
        f.unwrap();
    }
    c
}

/// Small enough for Miri: a cursor made from an index holding checkpoints records from the
/// first one past them, so an index holding fewer does not take it, even one whose frontier
/// is where the cursor started; it is left as it was.
#[test]
fn a_cursor_of_a_fuller_index_does_not_join_an_emptier_one() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let options = IndexOptions::new().with_interval(4);
    let mut fuller = AreaIndex::new(&area, n, options).unwrap();
    assert!(!fuller.extend(&mut image, 16).unwrap());
    assert!(fuller.checkpoint_count() > 0);
    let mut c = small_read(&mut image, &area, (0, 1), CursorOptions::new().with_index(&fuller));
    let mut empty = AreaIndex::new(&area, n, options).unwrap();
    assert!(matches!(empty.absorb(&mut c), Err(Error::InvalidArgument(_))));
    assert_eq!(empty, AreaIndex::new(&area, n, options).unwrap());
}

/// Small enough for Miri: an absorbed cursor drops the checkpoints it recorded, so another
/// index cannot take them from it afterwards.
#[test]
fn an_absorbed_cursor_drops_its_checkpoints() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let options = IndexOptions::new().with_interval(4);
    let mut index = AreaIndex::new(&area, n, options).unwrap();
    let mut c = small_read(&mut image, &area, (0, 5), CursorOptions::new().with_index(&index));
    index.absorb(&mut c).unwrap();
    assert!(index.checkpoint_count() > 0 && !index.is_complete());
    let mut other = AreaIndex::new(&area, n, options).unwrap();
    let _ = other.absorb(&mut c);
    assert_eq!(other.checkpoint_count(), 0);
}

/// Small enough for Miri: an index takes its image from a cursor only when it takes
/// something from it. A cursor made without an index brings nothing: the index absorbing it
/// stays of no image, and another image of the same key extends it.
#[test]
fn a_cursor_that_brings_nothing_does_not_bind_the_index() {
    let (mut x, area) = harness::seek_area();
    let (mut y, _) = harness::seek_area();
    let n = x.sector_count();
    let mut index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(4)).unwrap();
    let mut c = small_read(&mut x, &area, (0, 1), CursorOptions::new());
    index.absorb(&mut c).unwrap();
    assert_eq!(index.checkpoint_count(), 0);
    index.extend(&mut y, 8).unwrap();
    assert!(index.checkpoint_count() > 0);
}

/// Small enough for Miri: more saved confirmations than the saved maximum of hints would be
/// dropped on loading, and the index would then save differently, so they are refused (#253).
/// The same bytes with room for the confirmation load and save unchanged.
#[test]
fn confirmations_beyond_the_saved_maximum_are_refused() {
    let (image, area) = harness::seek_area();
    let n = image.sector_count();
    let mut bytes =
        include_bytes!("regressions/seek_index/crash-122027e767ea9c1aba1588f02d41d45af9969961").to_vec();
    let refused = AreaIndex::from_bytes(&area, n, &harness::with_checksum(&bytes), usize::MAX);
    assert!(matches!(refused, Err(Error::InvalidArgument("seek index confirmations invalid"))));
    // The most seek hints kept (format version 2): one instead of none.
    bytes[92] = 1;
    let summed = harness::with_checksum(&bytes);
    let loaded = AreaIndex::from_bytes(&area, n, &summed, usize::MAX).unwrap();
    assert_eq!(loaded.confirmation_count(), 1);
    assert_eq!(loaded.to_bytes(), summed);
}

/// The FNV-1a (64-bit) checksum of saved bytes, rewritten after they were changed.
fn resum(bytes: &mut [u8]) {
    let body = bytes.len() - 8;
    let sum = bytes[..body]
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    bytes[body..].copy_from_slice(&sum.to_le_bytes());
}

/// Small enough for Miri (#458): merging never joins a loaded index's forged checkpoint
/// with genuine ones. Checkpoints both indexes hold must be equal, so a merge takes all of
/// one index's, which loading checked: here both orders are refused, the indexes
/// unchanged; and an empty index takes the forged one whole, which saves as it loaded.
#[test]
fn merging_never_joins_a_forged_checkpoint() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    // Two checkpoints, the second's `a` (0) made 13: the #458 forgery past the area's first
    // sector, where loading accepts it.
    let mut start = AreaIndex::new(&area, n, IndexOptions::new().with_interval(1)).unwrap();
    while start.checkpoint_count() < 2 {
        start.extend(&mut image, 0).unwrap();
    }
    let mut bytes = start.to_bytes();
    assert_eq!(bytes[104..108], 0u32.to_le_bytes());
    bytes[104..108].copy_from_slice(&13u32.to_le_bytes());
    resum(&mut bytes);
    let forged = AreaIndex::from_bytes(&area, n, &bytes, usize::MAX).unwrap();
    let mut genuine = start.clone();
    while !genuine.extend(&mut image, 1000).unwrap() {}
    let genuine_bytes = genuine.to_bytes();
    let mut a = forged.clone();
    assert!(matches!(a.merge(&genuine), Err(Error::InvalidArgument("seek indexes differ"))));
    assert_eq!(a.to_bytes(), bytes);
    let mut b = genuine.clone();
    assert!(matches!(b.merge(&forged), Err(Error::InvalidArgument("seek indexes differ"))));
    assert_eq!(b.to_bytes(), genuine_bytes);
    let mut empty = AreaIndex::new(&area, n, IndexOptions::new().with_interval(1)).unwrap();
    empty.merge(&forged).unwrap();
    assert_eq!(empty.to_bytes(), bytes);
}

/// The damage record of saved bytes (#441): from its header to the checksum, found from
/// the end, and the offset of its header.
fn damage_record(bytes: &[u8]) -> (usize, &[u8]) {
    let u = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap()) as usize;
    let end = bytes.len() - 8;
    let at = (80..end - 16)
        .rev()
        .find(|&o| {
            let (r, d, m) = (u(o), u(o + 4), u(o + 8));
            u(o + 12) == 0
                && (1..64).contains(&r)
                && (1..=64).contains(&d)
                && m < 64
                && o + 16 + 8 * r + 40 * d + 4 * m == end
        })
        .unwrap();
    (at, &bytes[at..end])
}

/// Small enough for Miri (#458): a loaded damage record whose last checkpoint claims a
/// larger `a` than its scan had. Reads from before it record a genuine scan's checkpoints
/// past it, with a smaller `a`: neither absorbing them nor merging an index that holds them
/// joins them to the forged one, so the record stays as loaded and the index saves to
/// bytes that load. The genuine record takes the same reads and merge.
#[test]
fn damage_checkpoints_that_do_not_continue_a_forged_record_are_not_joined() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let p = area.playtime_frames();
    let options = IndexOptions::new().with_interval(2);
    let mut partial = AreaIndex::new(&area, n, options).unwrap();
    while !partial.extend(&mut image, 1000).unwrap() {}
    let mut full = partial.clone();
    image.unreadable_sectors().insert(10, 1);
    partial.extend_past_marks(&mut image, 6).unwrap();
    while !full.extend_past_marks(&mut image, 64).unwrap() {}
    let mut bytes = partial.to_bytes();
    let (at, record) = damage_record(&bytes);
    let (r, d) = (
        u32::from_le_bytes(record[..4].try_into().unwrap()),
        u32::from_le_bytes(record[4..8].try_into().unwrap()),
    );
    assert_eq!((r, d), (1, 2), "one run, two checkpoints");
    // The last checkpoint's `a`, 2, made 19.
    let a = at + 16 + 8 + 40 + 8;
    assert_eq!(bytes[a..a + 4], 2u32.to_le_bytes());
    bytes[a..a + 4].copy_from_slice(&19u32.to_le_bytes());
    resum(&mut bytes);
    let forged = AreaIndex::from_bytes(&area, n, &bytes, usize::MAX).unwrap();
    let forged_record = damage_record(&bytes).1.to_vec();
    let check = |index: &AreaIndex, what: &str| {
        let saved = index.to_bytes();
        let loaded = AreaIndex::from_bytes(&area, n, &saved, usize::MAX);
        assert!(loaded.is_ok_and(|l| l.to_bytes() == saved), "{what}: saves to bytes that do not load");
        damage_record(&saved).1.to_vec()
    };
    for start in [&forged, &partial] {
        let mut copy = start.clone();
        for first in [0, 5, p / 2] {
            let mut c =
                TrackCursor::open_range(&area, first, p, n, CursorOptions::new().with_index(start)).unwrap();
            while let Some(f) = c.next_frame(&mut image) {
                f.unwrap();
            }
            copy.absorb(&mut c).unwrap();
        }
        let absorbed = check(&copy, "absorbed");
        let mut merged = start.clone();
        merged.merge(&full).unwrap();
        let merged = check(&merged, "merged");
        if std::ptr::eq(start, &forged) {
            assert_eq!(absorbed, forged_record, "a forged record took a scan's checkpoints");
            assert_eq!(merged, forged_record, "a forged record took a merged index's checkpoints");
        } else {
            assert!(absorbed.len() > forged_record.len(), "the genuine record did not grow");
            assert_eq!(
                merged,
                damage_record(&full.to_bytes()).1,
                "the genuine record did not take the merge"
            );
        }
    }
}

/// `bytes` of a saved index of the area of [`harness::seek_area`] without damage record
/// or seek hints (its malformed LSNs last), with every checkpoint's and the end state's
/// malformed count made 0 and no malformed LSN kept: consistent, so loading accepts it,
/// but not of the area, whose sector 10 is malformed (#461).
fn without_malformed(bytes: &[u8]) -> Vec<u8> {
    let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap()) as usize;
    let (n, m) = (u32_at(36), u32_at(48));
    assert_eq!(m, 1, "the area's malformed sector is kept");
    let mut out = bytes[..bytes.len() - 8 - 4 * m].to_vec();
    out[48..52].copy_from_slice(&0u32.to_le_bytes());
    out[72..80].copy_from_slice(&0u64.to_le_bytes());
    for j in 0..n {
        let at = 80 + j * 24 + 8;
        out[at..at + 8].copy_from_slice(&0u64.to_le_bytes());
    }
    out.extend_from_slice(&[0; 8]);
    resum(&mut out);
    out
}

/// Reads frames `[first, p)` of the area of [`harness::seek_area`] through `index`, and
/// absorbs the cursor into `into`: whether it was taken. Either way `into` saves to bytes
/// that load to it; refused, it is unchanged.
fn read_and_absorb<R: std::io::Read + std::io::Seek>(
    image: &mut scarletbook::Image<R>,
    area: &scarletbook::Area,
    first: u32,
    index: &AreaIndex,
    into: &mut AreaIndex,
) -> bool {
    let (n, p) = (image.sector_count(), area.playtime_frames());
    let mut c = TrackCursor::open_range(area, first, p, n, CursorOptions::new().with_index(index)).unwrap();
    while let Some(f) = c.next_frame(image) {
        f.unwrap();
    }
    let before = into.to_bytes();
    let taken = into.absorb(&mut c);
    if let Err(e) = &taken {
        assert!(
            matches!(e, Error::InvalidArgument("cursor's checkpoints differ from the seek index")),
            "{e:?}"
        );
        assert_eq!(into.to_bytes(), before, "a refused absorb changed the index");
    }
    let saved = into.to_bytes();
    let loaded = AreaIndex::from_bytes(area, n, &saved, usize::MAX);
    assert!(loaded.is_ok_and(|l| l.to_bytes() == saved), "[{first}, {p}): saves to bytes that do not load");
    taken.is_ok()
}

/// Small enough for Miri (#461): loading refuses a checkpoint whose malformed count is not
/// that of the malformed sectors kept below it (here 1 at LSN 8, below which none is kept),
/// and a checkpoint 0 whose `a` is not 0. A loaded index whose counts are consistent but
/// not of the image (none counted) still meets a scan that finds sector 10 malformed: the
/// checkpoints a read from frame 0 records past the frontier would keep it below
/// checkpoints that count none, so absorbing them is refused, with the index unchanged,
/// instead of leaving an index that saves to bytes loading refuses. The genuine index takes
/// the same read.
#[test]
fn checkpoints_whose_malformed_sectors_differ_from_their_count_are_refused() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let mut genuine = AreaIndex::new(&area, n, IndexOptions::new().with_interval(4)).unwrap();
    genuine.extend(&mut image, 13).unwrap();
    assert_eq!(genuine.checkpoint_count(), 4);
    let bytes = genuine.to_bytes();
    // Checkpoint 2's malformed count (after its `a` and `c - r`) made 1; checkpoint 0's `a`
    // made 1.
    for (at, value) in [(80 + 2 * 24 + 8, 1u8), (80, 1)] {
        let mut forged = bytes.clone();
        assert_eq!(forged[at], 0);
        forged[at] = value;
        resum(&mut forged);
        assert!(AreaIndex::from_bytes(&area, n, &forged, usize::MAX).is_err(), "offset {at}");
    }
    let forged = AreaIndex::from_bytes(&area, n, &without_malformed(&bytes), usize::MAX).unwrap();
    let mut copy = forged.clone();
    assert!(!read_and_absorb(&mut image, &area, 0, &forged, &mut copy), "a scan not of the index was taken");
    let mut copy = genuine.clone();
    assert!(read_and_absorb(&mut image, &area, 0, &genuine, &mut copy));
    assert!(copy.is_complete());
}

/// Small enough for Miri (#461): the same for a damage record. A record whose
/// checkpoints count no malformed sector (consistent, so loading accepts it) meets a read
/// from frame 0 that finds sector 10 malformed before the unreadable sector 12: the
/// record does not take the checkpoints it records past its last, which would keep sector
/// 10 below checkpoints that count none, and the index saves to bytes that load. The
/// genuine record takes them.
#[test]
fn damage_checkpoints_whose_malformed_sectors_differ_from_their_count_are_not_joined() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let mut partial = AreaIndex::new(&area, n, IndexOptions::new().with_interval(2)).unwrap();
    while !partial.extend(&mut image, 1000).unwrap() {}
    image.unreadable_sectors().insert(12, 1);
    partial.extend_past_marks(&mut image, 6).unwrap();
    let mut bytes = partial.to_bytes();
    let (at, record) = damage_record(&bytes);
    let u = |o: usize| u32::from_le_bytes(record[o..o + 4].try_into().unwrap()) as usize;
    let (r, d, m) = (u(0), u(4), u(8));
    assert_eq!((r, d, m), (1, 2, 1), "one run, two checkpoints, sector 10");
    // Each checkpoint's malformed count (after its LSN, runs, `a` and `c - r`) made 0, and
    // no malformed LSN kept.
    for j in 0..d {
        let c = at + 16 + 8 * r + 40 * j + 16;
        assert_eq!(bytes[c..c + 8], 1u64.to_le_bytes());
        bytes[c..c + 8].copy_from_slice(&0u64.to_le_bytes());
    }
    bytes[at + 8..at + 12].copy_from_slice(&0u32.to_le_bytes());
    let end = bytes.len() - 8;
    bytes.drain(end - 4..end);
    resum(&mut bytes);
    let forged = AreaIndex::from_bytes(&area, n, &bytes, usize::MAX).unwrap();
    let held = damage_record(&bytes).1.to_vec();
    let mut copy = forged.clone();
    read_and_absorb(&mut image, &area, 0, &forged, &mut copy);
    assert_eq!(damage_record(&copy.to_bytes()).1, held, "a scan not of the record was joined");
    let mut copy = partial.clone();
    read_and_absorb(&mut image, &area, 0, &partial, &mut copy);
    let grown = damage_record(&copy.to_bytes()).1.len();
    assert!(grown > damage_record(&partial.to_bytes()).1.len(), "the genuine record did not grow");
}

/// Small enough for Miri (#461): checkpoints that hold different frames under assembly
/// never share one stored buffer. A loaded index whose last checkpoint (LSN 56, inside
/// frame 5, which starts at sector 20) holds that frame with another number (6) meets a
/// read from frame 4, which records the next checkpoint holding frame 5 from the same
/// sector: it is taken without storing that frame (replayed instead), so the index saves
/// to bytes that load, which require the checkpoints of one buffer to hold the same frame.
#[test]
fn checkpoints_holding_other_frames_do_not_share_a_stored_frame() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let mut genuine = AreaIndex::new(&area, n, IndexOptions::new().with_interval(4)).unwrap();
    while genuine.checkpoint_count() < 15 {
        genuine.extend(&mut image, 0).unwrap();
    }
    assert_eq!(genuine.checkpoint_count(), 15);
    let mut bytes = genuine.to_bytes();
    let u = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as usize;
    let (count, f, h) = (u(&bytes, 36), u(&bytes, 40), u(&bytes, 44));
    let mut at = 80 + 24 * count;
    for _ in 0..f {
        at += 8 + u(&bytes, at + 4);
    }
    // The last held frame: checkpoint 14's, frame 5 from sector 20.
    let held = at + 24 * (h - 1);
    assert_eq!((u(&bytes, held), u(&bytes, held + 12)), (14, 5));
    bytes[held + 12..held + 16].copy_from_slice(&6u32.to_le_bytes());
    resum(&mut bytes);
    let forged = AreaIndex::from_bytes(&area, n, &bytes, usize::MAX).unwrap();
    let mut copy = forged.clone();
    assert!(read_and_absorb(&mut image, &area, 4, &forged, &mut copy));
    assert!(copy.checkpoint_count() > 15, "the read's checkpoints were not taken");
    let mut copy = genuine.clone();
    assert!(read_and_absorb(&mut image, &area, 4, &genuine, &mut copy));
}

/// A DST sector starting frame `number` (sector count `count`) with a packet of `len`
/// bytes.
fn start_sector(number: u32, count: u8, len: u16) -> [u8; 2048] {
    let mut s = [0u8; 2048];
    s[0] = 1 | (1 << 2) | (1 << 5);
    s[1..3].copy_from_slice(&((1u16 << 15) | (2 << 11) | len).to_be_bytes());
    s[3..6].copy_from_slice(&[(number / 4500) as u8, (number / 75 % 60) as u8, (number % 75) as u8]);
    s[6] = (count & 0x1F) << 2;
    s
}

/// A DST sector of `k` continuation packets of `len` bytes each.
fn continuation(k: u8, len: u16) -> [u8; 2048] {
    let mut s = [0u8; 2048];
    s[0] = 1 | (k << 5);
    for p in 0..usize::from(k) {
        s[1 + 2 * p..3 + 2 * p].copy_from_slice(&((2u16 << 11) | len).to_be_bytes());
    }
    s
}

/// A sector whose packet runs past its end: malformed, and it leaves the frame under
/// assembly as it is.
fn overrun() -> [u8; 2048] {
    let mut s = [0u8; 2048];
    s[0] = 1 << 5;
    s[1..3].copy_from_slice(&((2u16 << 11) | 2047).to_be_bytes());
    s
}

fn spec_of(audio: Vec<[u8; 2048]>) -> (Vec<u8>, u32) {
    let playtime = (7 * audio.len() as u32).min(300);
    let spec = Spec { channels: 2, playtime, tracks: vec![TrackSpec { start: 0, duration: 1 }], audio };
    (spec.build(), playtime)
}

/// A frame under assembly of nearly 64 KiB followed by hundreds of sectors without
/// packets: every checkpoint inside it shares one buffer, so a budget of one frame stores
/// them all and a resume anywhere in it replays nothing.
#[test]
#[cfg_attr(miri, ignore = "reads a few hundred sectors")]
fn checkpoints_share_one_frame_buffer() {
    let mut audio = vec![start_sector(0, 1, 10), start_sector(1, 31, 2000)];
    audio.extend(vec![continuation(1, 2000); 31]);
    audio.extend(vec![continuation(0, 0); 300]);
    audio.push(start_sector(2, 1, 10));
    let (img, playtime) = spec_of(audio);
    let mut d = Disc::open(Cursor::new(img)).unwrap();
    let area = d.toc().areas[0].clone();
    let n = d.toc().sectors;
    let options = IndexOptions::new().with_interval(1).with_inline_budget(70_000);
    let mut index = AreaIndex::new(&area, n, options).unwrap();
    while !index.extend(d.image_mut(), 1000).unwrap() {}
    assert!(index.memory() < 2 * 70_000 + 40 * index.checkpoint_count(), "{}", index.memory());
    let c = TrackCursor::open_range(&area, 1, playtime, n, CursorOptions::new().with_index(&index)).unwrap();
    let (got, c) = frames(&mut d, c);
    let ResumedFrom::Checkpoint { lsn, replay_from, .. } = c.resumed_from() else {
        panic!("{:?}", c.resumed_from())
    };
    assert!(lsn > common::AUDIO_LSN as u64 + 300, "{lsn}");
    assert_eq!(replay_from, lsn, "stored, not replayed");
    assert_eq!(got, straight(&mut d, 1, playtime));
    // Saved and loaded, the buffer stays shared.
    let loaded = AreaIndex::from_bytes(&area, n, &index.to_bytes(), usize::MAX).unwrap();
    assert_eq!(loaded, index);
    // Loaded within a caller's smaller budget, the frame is dropped and replayed instead,
    // with the same frames.
    let small = AreaIndex::from_bytes(&area, n, &index.to_bytes(), 1000).unwrap();
    assert_eq!(small.options().inline_budget, 1000);
    assert!(small.memory() < index.memory());
    let c = TrackCursor::open_range(&area, 1, playtime, n, CursorOptions::new().with_index(&small)).unwrap();
    let (got, c) = frames(&mut d, c);
    let ResumedFrom::Checkpoint { lsn, replay_from, .. } = c.resumed_from() else { panic!() };
    assert!(replay_from < lsn, "replayed");
    assert_eq!(got, straight(&mut d, 1, playtime));
    assert!(index.to_bytes().len() < 70_000 + 60 * index.checkpoint_count());
}

/// A reader that fails every read reaching past `limit` bytes.
struct FailsPast {
    inner: Cursor<Vec<u8>>,
    limit: u64,
}

impl std::io::Read for FailsPast {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.inner.position() + buf.len() as u64 > self.limit {
            return Err(std::io::Error::other("injected failure"));
        }
        self.inner.read(buf)
    }
}

impl std::io::Seek for FailsPast {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// A read error part way through a replay: the malformed sectors replayed are not counted
/// on top of the checkpoint's count, which already holds them.
#[test]
#[cfg_attr(miri, ignore = "reads a few hundred sectors")]
fn a_read_error_during_replay_counts_nothing_twice() {
    // Malformed sectors 0..10; a frame from sector 10, with malformed sectors 11..21 and
    // 60 sectors without packets inside it, so that the checkpoint at 72 replays from 10.
    let mut audio = vec![overrun(); 10];
    audio.push(start_sector(0, 3, 100));
    audio.extend(vec![overrun(); 10]);
    audio.extend(vec![continuation(0, 0); 60]);
    audio.extend([continuation(1, 100), continuation(1, 100), start_sector(1, 1, 10)]);
    let (img, playtime) = spec_of(audio);
    let mut d = Disc::open(Cursor::new(img.clone())).unwrap();
    let area = d.toc().areas[0].clone();
    let n = d.toc().sectors;
    let options = IndexOptions::new().with_interval(8).with_inline_budget(0);
    let mut index = AreaIndex::new(&area, n, options).unwrap();
    while !index.extend(d.image_mut(), 1000).unwrap() {}
    let s0 = common::AUDIO_LSN as u64;
    // The second read chunk of the replay fails.
    let limit = (s0 + 10 + 32) * 2048 + 1;
    let mut failing = Disc::open(FailsPast { inner: Cursor::new(img), limit }).unwrap();
    let c = TrackCursor::open_range(&area, 1, playtime, n, CursorOptions::new().with_index(&index)).unwrap();
    let ResumedFrom::Checkpoint { lsn, replay_from, .. } = c.resumed_from() else { panic!() };
    assert_eq!((lsn - s0, replay_from - s0), (80, 10));
    let mut it = failing.read_frames(c);
    assert!(matches!(it.next(), Some(Err(Error::Io(_)))));
    assert_eq!(it.malformed_sectors(), 20, "the checkpoint's count, nothing replayed added");
    assert_eq!(it.warnings().len(), 20);
}

/// Two images of the same size and layout, different contents (#90): an index built from
/// one refuses the other's cursors (which stop recording), its reads (`extend`) and an
/// index built from it (`merge`); a loaded index takes the image of its first absorb.
#[test]
#[cfg_attr(miri, ignore = "reads a few hundred sectors")]
fn an_index_is_of_one_image() {
    let (mut x, p) = disc(200, 0);
    let (mut y, _) = disc(200, 0x5A);
    let area = x.toc().areas[0].clone();
    let n = x.toc().sectors;
    assert_eq!((area.clone(), n), (y.toc().areas[0].clone(), y.toc().sectors), "same key");
    let options = IndexOptions::new().with_interval(8);
    let mut index = AreaIndex::new(&area, n, options).unwrap();
    index.extend(x.image_mut(), 40).unwrap();
    let before = index.clone();
    // A cursor of Y that recorded checkpoints (made from an empty index, so no digest
    // check stops it), read through Y and absorbed: refused, and it stops recording
    // (absorbing it again does nothing).
    let empty = AreaIndex::new(&area, n, options).unwrap();
    let mut c = TrackCursor::open_range(&area, 150, p, n, CursorOptions::new().with_index(&empty)).unwrap();
    while let Some(f) = c.next_frame(y.image_mut()) {
        f.unwrap();
    }
    assert!(matches!(index.absorb(&mut c), Err(Error::InvalidArgument(_))));
    assert_eq!(index, before);
    let mut fresh = AreaIndex::new(&area, n, options).unwrap();
    fresh.absorb(&mut c).unwrap();
    assert_eq!(fresh.checkpoint_count(), 0, "the refused cursor recorded nothing more");
    // Extending with Y: refused.
    assert!(matches!(index.extend(y.image_mut(), 40), Err(Error::InvalidArgument(_))));
    assert_eq!(index, before);
    // Merging an index of Y: refused, both unchanged.
    let mut of_y = AreaIndex::new(&area, n, options).unwrap();
    of_y.extend(y.image_mut(), 100).unwrap();
    let mut merged = index.clone();
    assert!(matches!(merged.merge(&of_y), Err(Error::InvalidArgument(_))));
    assert_eq!(merged, index);
    // X's own cursors and reads go on.
    let mut c = TrackCursor::open_range(&area, 0, p, n, CursorOptions::new().with_index(&index)).unwrap();
    while let Some(f) = c.next_frame(x.image_mut()) {
        f.unwrap();
    }
    index.absorb(&mut c).unwrap();
    assert!(index.is_complete());
    // Saved and loaded, the index has no image until its first absorb or extend: then
    // it is of that one.
    let mut loaded = AreaIndex::from_bytes(&area, n, &index.to_bytes(), usize::MAX).unwrap();
    assert_eq!(loaded, index, "the image is not part of the saved state");
    let mut c = TrackCursor::open_range(
        &area,
        0,
        1,
        n,
        CursorOptions::new().with_index(&AreaIndex::new(&area, n, options).unwrap()),
    )
    .unwrap();
    while let Some(f) = c.next_frame(y.image_mut()) {
        f.unwrap();
    }
    loaded.absorb(&mut c).unwrap();
    let mut cx = TrackCursor::open_range(
        &area,
        0,
        1,
        n,
        CursorOptions::new().with_index(&AreaIndex::new(&area, n, options).unwrap()),
    )
    .unwrap();
    while let Some(f) = cx.next_frame(x.image_mut()) {
        f.unwrap();
    }
    assert!(matches!(loaded.absorb(&mut cx), Err(Error::InvalidArgument(_))));
}

/// Discs made from one by `share` and `clone` read the same image: their cursors feed one
/// caller-kept index.
#[test]
#[cfg_attr(miri, ignore = "reads a few hundred sectors")]
fn shares_feed_one_index() {
    let (x, p) = disc(200, 0);
    let bytes = x.into_inner().into_inner();
    let mut a =
        Disc::open(scarletbook::ReadAtReader::new(std::sync::Arc::<[u8]>::from(bytes.clone()))).unwrap();
    let mut b = a.clone();
    let mut s = a.share(Cursor::new(bytes)).unwrap();
    let area = a.toc().areas[0].clone();
    let n = a.toc().sectors;
    let mut index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(8)).unwrap();
    index.extend(a.image_mut(), 30).unwrap();
    index.extend(b.image_mut(), 30).unwrap();
    let mut c = TrackCursor::open_range(&area, 100, p, n, CursorOptions::new().with_index(&index)).unwrap();
    while let Some(f) = c.next_frame(s.image_mut()) {
        f.unwrap();
    }
    index.absorb(&mut c).unwrap();
    assert!(index.is_complete());
}

/// Small enough for Miri (#465, surviving mutants): forged counts are refused against the
/// bytes given before anything is allocated for them. An index's header claiming every
/// boundary's checkpoint with no body, and a damage record claiming every boundary's
/// damage checkpoint with nothing after it, fail as invalid counts, not as truncated.
#[test]
fn counts_past_the_bytes_given_are_refused_first() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let options = IndexOptions::new().with_interval(2);
    let mut index = AreaIndex::new(&area, n, options).unwrap();
    let mut header = index.to_bytes()[..80].to_vec();
    let u = |o: usize| u32::from_le_bytes(header[o..o + 4].try_into().unwrap());
    // The area's boundaries at interval 2: from its first audio LSN through its last.
    let boundaries = (u(20) + 1 - u(16)).div_ceil(2);
    header[36..40].copy_from_slice(&boundaries.to_le_bytes());
    header.extend_from_slice(&[0; 8]);
    resum(&mut header);
    let refused = AreaIndex::from_bytes(&area, n, &header, usize::MAX);
    assert!(matches!(refused, Err(Error::InvalidArgument("seek index counts invalid"))), "{refused:?}");

    while !index.extend(&mut image, 1000).unwrap() {}
    image.unreadable_sectors().insert(10, 1);
    index.extend_past_marks(&mut image, 6).unwrap();
    let bytes = index.to_bytes();
    let (at, _) = damage_record(&bytes);
    let mut forged = bytes[..at].to_vec();
    for v in [1, boundaries, 0, 0] {
        forged.extend_from_slice(&v.to_le_bytes());
    }
    forged.extend_from_slice(&[0; 8]);
    resum(&mut forged);
    let refused = AreaIndex::from_bytes(&area, n, &forged, usize::MAX);
    assert!(
        matches!(refused, Err(Error::InvalidArgument("seek index damage record invalid"))),
        "{refused:?}"
    );
    // The damage record counts towards the index's memory. A clone, so that the vectors'
    // capacities match those of the copy without damage.
    let index = index.clone();
    // At least the one run of unreadable sectors, two u64.
    assert!(index.memory() >= index.without_damage().memory() + 16);
}

/// Small enough for Miri (#465): a complete index whose `a` at the end is past the largest
/// frame number (specification 4, 4.5) is refused; one at it loads.
#[test]
fn an_end_state_past_the_largest_frame_number_is_refused() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let mut index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(16)).unwrap();
    while !index.extend(&mut image, 1000).unwrap() {}
    let mut bytes = index.to_bytes();
    assert_eq!(bytes[14] & 1, 1, "complete");
    for (a, ok) in [((255 * 60 + 255) * 75 + 255 + 1, true), ((255 * 60 + 255) * 75 + 255 + 2, false)] {
        bytes[64..68].copy_from_slice(&(a as u32).to_le_bytes());
        resum(&mut bytes);
        let loaded = AreaIndex::from_bytes(&area, n, &bytes, usize::MAX);
        assert_eq!(loaded.is_ok(), ok, "end a = {a}: {loaded:?}");
    }
}

/// Small enough for Miri (#465): an index compares unequal to itself before it was extended.
#[test]
fn an_extended_index_differs_from_a_fresh_one() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let fresh = AreaIndex::new(&area, n, IndexOptions::new().with_interval(16)).unwrap();
    let mut index = fresh.clone();
    assert_eq!(index, fresh);
    while !index.extend(&mut image, 1000).unwrap() {}
    assert_ne!(index, fresh);
}

/// Small enough for Miri (#465): an index that differs from the defaults only in its seek
/// hint options saves as version 2 and loads back equal.
#[test]
fn hint_options_alone_round_trip() {
    let (image, area) = harness::seek_area();
    let n = image.sector_count();
    let o = IndexOptions::new().with_inline_budget(5).with_hints(7, 3).with_interval(16);
    assert_eq!((o.interval, o.inline_budget, o.hint_spacing, o.max_hints), (16, 5, 7, 3));
    let options = IndexOptions::new().with_interval(16).with_hints(7, 3);
    let index = AreaIndex::new(&area, n, options).unwrap();
    let bytes = index.to_bytes();
    assert_eq!(bytes[8..12], 2u32.to_le_bytes());
    let loaded = AreaIndex::from_bytes(&area, n, &bytes, usize::MAX).unwrap();
    assert_eq!(loaded, index);
    assert_eq!(loaded.to_bytes(), bytes);
}

fn u32_at(bytes: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap())
}

fn put_u32(bytes: &mut [u8], o: usize, v: u32) {
    bytes[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

/// `bytes` with their checksum rewritten, loaded as an index of the area of
/// [`harness::seek_area`] with no bound of the caller's.
fn load_forged(area: &scarletbook::Area, n: u64, mut bytes: Vec<u8>) -> Result<AreaIndex, Error> {
    resum(&mut bytes);
    AreaIndex::from_bytes(area, n, &bytes, usize::MAX)
}

/// The largest frame number plus one (specification 4, 4.5).
const MAX_NEXT_ACCEPTABLE: u32 = (255 * 60 + 255) * 75 + 255 + 1;

/// Small enough for Miri (#465, surviving mutants): a checkpoint's `a` above the largest
/// frame number plus one, or checkpoint 0's other than 0, is refused; the largest itself
/// loads. So is a malformed count above the checkpoint's sectors, as a checkpoint, before
/// the malformed LSNs are compared with it.
#[test]
fn checkpoints_past_the_largest_frame_number_are_refused() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let mut index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(4)).unwrap();
    index.extend(&mut image, 13).unwrap();
    assert_eq!(index.checkpoint_count(), 4);
    let bytes = index.to_bytes();
    assert_eq!(bytes[14] & 1, 0, "partial: no end state");
    // Checkpoint 3's `a`, and checkpoint 0's.
    for (at, a, ok) in [
        (80 + 3 * 24, MAX_NEXT_ACCEPTABLE, true),
        (80 + 3 * 24, MAX_NEXT_ACCEPTABLE + 1, false),
        (80, 1, false),
        // Checkpoint 1's malformed count: 5 of its 4 sectors.
        (80 + 24 + 8, 5, false),
    ] {
        let mut forged = bytes.clone();
        put_u32(&mut forged, at, a);
        let loaded = load_forged(&area, n, forged);
        match ok {
            true => assert!(loaded.is_ok(), "offset {at}, a = {a}: {loaded:?}"),
            false => assert!(
                matches!(loaded, Err(Error::InvalidArgument("seek index checkpoint invalid"))),
                "offset {at}, a = {a}: {loaded:?}"
            ),
        }
    }
}

/// Small enough for Miri (#465, surviving mutants): a complete index holds a checkpoint at
/// every boundary, and its `a` and malformed count at the end are at least its last
/// checkpoint's: one missing its last checkpoint, or ending below it, is refused. So are
/// more stored frames than checkpoints holding one, as counts, before any is read.
#[test]
fn a_complete_index_short_of_its_checkpoints_or_end_is_refused() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let mut index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(16)).unwrap();
    while !index.extend(&mut image, 1000).unwrap() {}
    let bytes = index.to_bytes();
    let (count, f, h) = (u32_at(&bytes, 36), u32_at(&bytes, 40), u32_at(&bytes, 44));
    assert_eq!((bytes[14] & 1, count, f, h), (1, 4, 0, 0), "complete, no frame under assembly stored");
    let last = 80 + 24 * (count as usize - 1);
    let mut short = bytes[..bytes.len() - 8].to_vec();
    short.drain(last..last + 24);
    put_u32(&mut short, 36, count - 1);
    short.extend_from_slice(&[0; 8]);
    let loaded = load_forged(&area, n, short);
    assert!(matches!(loaded, Err(Error::InvalidArgument("seek index counts invalid"))), "{loaded:?}");
    let a = u32_at(&bytes, last);
    assert!(a > 0 && u32_at(&bytes, 64) >= a);
    let mut below = bytes.clone();
    put_u32(&mut below, 64, a - 1);
    let loaded = load_forged(&area, n, below);
    assert!(matches!(loaded, Err(Error::InvalidArgument("seek index end state invalid"))), "{loaded:?}");
    // The malformed count at the end, 1 (sector 10), made 0.
    let mut below = bytes.clone();
    assert_eq!(bytes[72..80], 1u64.to_le_bytes());
    below[72..80].copy_from_slice(&0u64.to_le_bytes());
    let loaded = load_forged(&area, n, below);
    assert!(matches!(loaded, Err(Error::InvalidArgument("seek index end state invalid"))), "{loaded:?}");
    // One stored frame (from sector 20, empty) that no checkpoint holds.
    let mut frame = bytes.clone();
    let after = 80 + 24 * count as usize;
    frame.splice(after..after, [20u32.to_le_bytes(), [0; 4]].concat());
    put_u32(&mut frame, 40, 1);
    let loaded = load_forged(&area, n, frame);
    assert!(matches!(loaded, Err(Error::InvalidArgument("seek index counts invalid"))), "{loaded:?}");
}

/// Small enough for Miri (#465, surviving mutants): stored frames under assembly are
/// refused out of order, held by a checkpoint with none under assembly (`c - r` 0), or
/// held longer than stored. Each forgery keeps the checkpoint's frame starting where its
/// buffer does: a second copy of the stored buffer, from the same sector or from the last
/// holding checkpoint's, which then holds it.
#[test]
fn stored_frames_out_of_order_or_held_past_their_bytes_are_refused() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let mut index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(2)).unwrap();
    while !index.extend(&mut image, 1000).unwrap() {}
    let bytes = index.to_bytes();
    let (count, f, h) = (u32_at(&bytes, 36) as usize, u32_at(&bytes, 40), u32_at(&bytes, 44) as usize);
    // Frame 5 from sector 20, held by the checkpoints more than REPLAY_SECTORS into it.
    assert_eq!(f, 1);
    assert!(h >= 2, "{h}");
    let buffer = 80 + 24 * count;
    let len = u32_at(&bytes, buffer + 4) as usize;
    let held = buffer + 8 + len;
    let last = held + 24 * (h - 1);
    let at = u32_at(&bytes, last) as usize;
    assert_eq!((u32_at(&bytes, buffer), u32_at(&bytes, last + 4)), (20, 0));
    let refused = |forged: Vec<u8>, what: &str| {
        let loaded = load_forged(&area, n, forged);
        assert!(
            matches!(loaded, Err(Error::InvalidArgument("seek index frame under assembly invalid"))),
            "{what}: {loaded:?}"
        );
    };
    // A second buffer, starting at `start`, held by the last holding checkpoint.
    let second = |start: u32| {
        let mut forged = bytes.clone();
        let mut copy = bytes[buffer..held].to_vec();
        put_u32(&mut copy, 0, start);
        forged.splice(held..held, copy);
        put_u32(&mut forged, 40, 2);
        put_u32(&mut forged, last + 8 + len + 4, 1);
        forged
    };
    refused(second(20), "two buffers from one sector");
    // From the checkpoint's own sector, which holds no frame under assembly.
    let mut forged = second(2 * at as u32);
    put_u32(&mut forged, 80 + 24 * at + 4, 0);
    refused(forged, "held at a checkpoint with c - r 0");
    let mut forged = bytes.clone();
    put_u32(&mut forged, last + 8, len as u32 + 1);
    refused(forged, "held past its buffer");
}

/// Small enough for Miri (#465, surviving mutants): saved seek hints are refused above
/// [`scarletbook::seek::MAX_HINTS`] kept, or at an LSN outside the area.
#[test]
fn seek_hints_past_their_bounds_are_refused() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let mut index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(4)).unwrap();
    while !index.extend(&mut image, 1000).unwrap() {}
    let p = area.playtime_frames();
    let mut cursor =
        TrackCursor::open_range(&area, 0, p, n, CursorOptions::new().with_index(&index)).unwrap();
    while let Some(f) = cursor.next_frame(&mut image) {
        f.unwrap();
    }
    index.absorb(&mut cursor).unwrap();
    let s = index.hint_count();
    let bytes = index.to_bytes();
    assert!(s > 0);
    assert_eq!((u32_at(&bytes, 8), bytes[14] & !3), (2, 0), "version 2, no damage record");
    // From the end: most kept (4), count (4), 0 (4), `s` hints of LSN (4) and `t` (4).
    let samples = bytes.len() - 8 - 8 * s;
    assert_eq!(u32_at(&bytes, samples - 8) as usize, s);
    let mut most = bytes.clone();
    put_u32(&mut most, samples - 12, scarletbook::seek::MAX_HINTS as u32 + 1);
    let loaded = load_forged(&area, n, most);
    assert!(matches!(loaded, Err(Error::InvalidArgument("seek index hints invalid"))), "{loaded:?}");
    let mut outside = bytes.clone();
    put_u32(&mut outside, bytes.len() - 16, u32_at(&bytes, 20) + 1);
    let loaded = load_forged(&area, n, outside);
    assert!(matches!(loaded, Err(Error::InvalidArgument("seek index hints invalid"))), "{loaded:?}");
}

/// Small enough for Miri (#465, surviving mutants): a damage record whose reserved field
/// is not 0 is refused, its counts all valid.
#[test]
fn a_damage_record_with_its_reserved_field_set_is_refused() {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let mut index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(2)).unwrap();
    while !index.extend(&mut image, 1000).unwrap() {}
    image.unreadable_sectors().insert(10, 1);
    index.extend_past_marks(&mut image, 6).unwrap();
    let mut bytes = index.to_bytes();
    let (at, _) = damage_record(&bytes);
    put_u32(&mut bytes, at + 12, 1);
    let loaded = load_forged(&area, n, bytes);
    assert!(matches!(loaded, Err(Error::InvalidArgument("seek index damage record invalid"))), "{loaded:?}");
}

/// Small enough for Miri (#465, surviving mutants): an area whose first six sectors are
/// malformed, then DST frames of one sector. At interval 2, checkpoint 3 counts all six
/// below it, as many as its sectors: the index saves and loads. With unreadable sector 12,
/// its damage record keeps the six, and one moved below the area's first sector is
/// refused.
#[test]
fn malformed_sectors_from_the_area_start() {
    let mut audio = vec![overrun(); 6];
    audio.extend((0..18).map(|i| start_sector(i, 1, 10)));
    let (img, _) = spec_of(audio);
    let mut d = Disc::open(Cursor::new(img)).unwrap();
    let area = d.toc().areas[0].clone();
    let n = d.toc().sectors;
    let s0 = common::AUDIO_LSN as u32;
    let mut index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(2)).unwrap();
    while !index.extend(d.image_mut(), 1000).unwrap() {}
    let bytes = index.to_bytes();
    assert_eq!(bytes[80 + 3 * 24 + 8..80 + 3 * 24 + 16], 6u64.to_le_bytes());
    assert_eq!(AreaIndex::from_bytes(&area, n, &bytes, usize::MAX).unwrap(), index);

    d.image_mut().unreadable_sectors().insert(u64::from(s0) + 12, 1);
    index.extend_past_marks(d.image_mut(), 6).unwrap();
    let mut bytes = index.to_bytes();
    let (at, record) = damage_record(&bytes);
    let (r, dc, m) = (u32_at(record, 0) as usize, u32_at(record, 4) as usize, u32_at(record, 8));
    assert_eq!(m, 6);
    let first = at + 16 + 8 * r + 40 * dc;
    assert_eq!(u32_at(&bytes, first), s0);
    assert!(AreaIndex::from_bytes(&area, n, &bytes, usize::MAX).is_ok());
    put_u32(&mut bytes, first, s0 - 1);
    let loaded = load_forged(&area, n, bytes);
    assert!(matches!(loaded, Err(Error::InvalidArgument("seek index damage record invalid"))), "{loaded:?}");
}

/// Small enough for Miri (#465, surviving mutants), reading no sector: a damage record
/// holds 1 to 4096 runs and at least one checkpoint. In an area of 10 000 sectors, an
/// otherwise valid record of 4096 runs (one sector each, one apart) and a checkpoint past
/// them loads, and of 4097 is refused; one run without a checkpoint is refused.
#[test]
fn damage_records_of_too_many_runs_or_no_checkpoint_are_refused() {
    let (_, mut area) = harness::seek_area();
    area.audio_end_lsn = 9_999;
    let n = 10_000;
    let index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(1)).unwrap();
    let plain = index.to_bytes();
    let record = |runs: u32, checkpoints: u32| {
        let mut bytes = plain[..plain.len() - 8].to_vec();
        bytes[14] |= 4;
        for v in [runs, checkpoints, 0, 0] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        for r in 0..runs {
            bytes.extend_from_slice(&(2 * r).to_le_bytes());
            bytes.extend_from_slice(&(2 * r + 1).to_le_bytes());
        }
        if checkpoints == 1 {
            // At the sector after the last run, after all of them: `a`, `c - r`, malformed
            // count, digest and lost stretch 0.
            for v in [2 * runs, runs] {
                bytes.extend_from_slice(&v.to_le_bytes());
            }
            bytes.extend_from_slice(&[0; 32]);
        }
        bytes.extend_from_slice(&[0; 8]);
        load_forged(&area, n, bytes)
    };
    let loaded = record(4096, 1).unwrap();
    assert_eq!(loaded.without_damage().to_bytes(), plain);
    for (runs, checkpoints) in [(4097, 1), (1, 0)] {
        let loaded = record(runs, checkpoints);
        assert!(
            matches!(loaded, Err(Error::InvalidArgument("seek index damage record invalid"))),
            "{runs} runs, {checkpoints} checkpoints: {loaded:?}"
        );
    }
}

/// Small enough for Miri (#465, surviving mutants), reading no sector: an index of a
/// multichannel area loads; so does the largest inline budget saved (`u32::MAX`, what an
/// index of any budget from 4 GiB saves), and one above it is refused.
#[test]
fn a_multichannel_index_and_the_largest_saved_budget_load() {
    let (image, mut area) = harness::seek_area();
    let n = image.sector_count();
    area.slot = Slot::Multichannel;
    let index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(16)).unwrap();
    let bytes = index.to_bytes();
    assert_eq!(bytes[12], 1, "multichannel");
    assert_eq!(AreaIndex::from_bytes(&area, n, &bytes, usize::MAX).unwrap(), index);

    let (_, area) = harness::seek_area();
    let options = IndexOptions::new().with_interval(16).with_inline_budget(usize::MAX);
    let mut bytes = AreaIndex::new(&area, n, options).unwrap().to_bytes();
    assert_eq!(bytes[56..64], u64::from(u32::MAX).to_le_bytes());
    let loaded = AreaIndex::from_bytes(&area, n, &bytes, usize::MAX).unwrap();
    assert_eq!(loaded.options().inline_budget, u32::MAX as usize);
    bytes[56..64].copy_from_slice(&(1u64 << 32).to_le_bytes());
    let loaded = load_forged(&area, n, bytes);
    assert!(
        matches!(loaded, Err(Error::InvalidArgument("seek index inline budget above 4 GiB"))),
        "{loaded:?}"
    );
}

/// The saved complete index of the area of [`harness::seek_area`] at interval 2, which
/// stores one frame under assembly (frame 5 from sector 20) held by `h` checkpoints, with
/// the offsets of that buffer and of its held entries.
fn stored_frame_bytes() -> (Vec<u8>, usize, usize, usize) {
    let (mut image, area) = harness::seek_area();
    let n = image.sector_count();
    let mut index = AreaIndex::new(&area, n, IndexOptions::new().with_interval(2)).unwrap();
    while !index.extend(&mut image, 1000).unwrap() {}
    let bytes = index.to_bytes();
    let (count, f, h) = (u32_at(&bytes, 36) as usize, u32_at(&bytes, 40), u32_at(&bytes, 44) as usize);
    assert_eq!(f, 1);
    assert!(h >= 2, "{h}");
    let buffer = 80 + 24 * count;
    assert_eq!(u32_at(&bytes, buffer), 20);
    let held = buffer + 8 + u32_at(&bytes, buffer + 4) as usize;
    (bytes, buffer, held, h)
}

/// Small enough for Miri (#465, surviving mutants): a stored frame under assembly of
/// 65 536 bytes loads, of 65 537 is refused; stored bytes exactly at the saved inline
/// budget load, one byte over it are refused. Loaded within a caller's bound, the last
/// stored frames are dropped until the rest fit, and no more: of two buffers, one is kept
/// within the first's length, none within one byte less. Under Miri, without the frames of
/// 64 KiB.
#[test]
fn stored_frames_at_their_bounds() {
    let (area, n) = {
        let (image, area) = harness::seek_area();
        (area, image.sector_count())
    };
    let (bytes, buffer, held, h) = stored_frame_bytes();
    let len = u32_at(&bytes, buffer + 4) as usize;
    assert!(len >= 3, "{len}");
    let loaded = |len: usize| {
        let mut forged = bytes.clone();
        forged.splice(held..held, std::iter::repeat_n(0, len - u32_at(&bytes, buffer + 4) as usize));
        put_u32(&mut forged, buffer + 4, len as u32);
        load_forged(&area, n, forged)
    };
    if !cfg!(miri) {
        assert!(loaded(65_536).is_ok());
        let refused = loaded(65_537);
        assert!(
            matches!(refused, Err(Error::InvalidArgument("seek index frame under assembly invalid"))),
            "{refused:?}"
        );
    }
    for (budget, ok) in [(len, true), (len - 1, false)] {
        let mut forged = bytes.clone();
        forged[56..64].copy_from_slice(&(budget as u64).to_le_bytes());
        let loaded = load_forged(&area, n, forged);
        match ok {
            true => assert!(loaded.is_ok(), "budget {budget}: {loaded:?}"),
            false => assert!(
                matches!(loaded, Err(Error::InvalidArgument("seek index frame under assembly invalid"))),
                "budget {budget}: {loaded:?}"
            ),
        }
    }

    // A second buffer, a copy of the first from sector 21, held by the last holding
    // checkpoint, whose frame under assembly is made to start there.
    let last = held + 24 * (h - 1);
    let at = u32_at(&bytes, last);
    let mut two = bytes.clone();
    put_u32(&mut two, 80 + 24 * at as usize + 4, 2 * at - 21);
    let mut copy = bytes[buffer..held].to_vec();
    put_u32(&mut copy, 0, 21);
    two.splice(held..held, copy);
    put_u32(&mut two, 40, 2);
    put_u32(&mut two, last + 8 + len + 4, 1);
    resum(&mut two);
    let stored = |max: usize| {
        let loaded = AreaIndex::from_bytes(&area, n, &two, max).unwrap();
        u32_at(&loaded.to_bytes(), 40)
    };
    assert_eq!(stored(usize::MAX), 2);
    assert_eq!(stored(len), 1, "within the first buffer's length");
    assert_eq!(stored(len - 1), 0, "within less");
}

/// Small enough for Miri (#465, surviving mutants): the checkpoints holding one stored
/// buffer are each held once, with lengths that never decrease and one frame number, below
/// the largest plus one; a plain DSD frame under assembly (kind 1) loads.
#[test]
fn held_frames_under_assembly_at_their_bounds() {
    let (area, n) = {
        let (image, area) = harness::seek_area();
        (area, image.sector_count())
    };
    let (bytes, _, held, h) = stored_frame_bytes();
    let last = held + 24 * (h - 1);
    let prev = last - 24;
    let mut plain = bytes.clone();
    for j in 0..h {
        plain[held + 24 * j + 20] = 1;
    }
    assert!(load_forged(&area, n, plain).is_ok());
    let refused = |forged: Vec<u8>, what: &str| {
        let loaded = load_forged(&area, n, forged);
        assert!(
            matches!(loaded, Err(Error::InvalidArgument("seek index frame under assembly invalid"))),
            "{what}: {loaded:?}"
        );
    };
    let mut twice = bytes.clone();
    put_u32(&mut twice, last, u32_at(&bytes, prev));
    put_u32(&mut twice, last + 8, u32_at(&bytes, prev + 8));
    refused(twice, "one checkpoint held twice");
    let mut shorter = bytes.clone();
    put_u32(&mut shorter, last + 8, u32_at(&bytes, prev + 8) - 1);
    refused(shorter, "a held length decreasing");
    let mut other = bytes.clone();
    put_u32(&mut other, last + 12, u32_at(&bytes, prev + 12) + 1);
    refused(other, "another frame number in one buffer");
    let mut largest = bytes.clone();
    for j in 0..h {
        put_u32(&mut largest, held + 24 * j + 12, MAX_NEXT_ACCEPTABLE);
    }
    refused(largest, "frame number past the largest");
}

/// Small enough for Miri (#465, surviving mutants), reading no sector: a version 2 index
/// that adds nothing to version 1 is refused; so is a fingerprint without its flag, and
/// more hints than the saved maximum. The most hints [`scarletbook::seek::MAX_HINTS`]
/// round-trips.
#[test]
fn version_2_sections_at_their_bounds() {
    let (image, area) = harness::seek_area();
    let n = image.sector_count();
    let refused = |forged: Vec<u8>, what: &str| {
        let loaded = load_forged(&area, n, forged);
        assert!(
            matches!(loaded, Err(Error::InvalidArgument("seek index hints invalid"))),
            "{what}: {loaded:?}"
        );
    };
    let v1 = AreaIndex::new(&area, n, IndexOptions::new().with_interval(16)).unwrap().to_bytes();
    assert_eq!((u32_at(&v1, 8), v1[14]), (1, 0));
    // Re-tagged version 2 with the hints section: fingerprint 0, the default spacing and
    // most kept (or spacing 7), no hint.
    let v2 = |spacing: u32| {
        let mut out = v1[..v1.len() - 8].to_vec();
        put_u32(&mut out, 8, 2);
        out.extend_from_slice(&[0; 8]);
        for v in [spacing, scarletbook::seek::DEFAULT_MAX_HINTS as u32, 0, 0] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&[0; 8]);
        out
    };
    assert!(load_forged(&area, n, v2(7)).is_ok());
    refused(v2(scarletbook::seek::DEFAULT_HINT_SPACING), "version 2 adding nothing");

    let options = IndexOptions::new().with_interval(16).with_hints(7, 1);
    let bytes = AreaIndex::new(&area, n, options).unwrap().to_bytes();
    assert_eq!((u32_at(&bytes, 8), bytes[14]), (2, 0), "version 2, no fingerprint");
    let hints = bytes.len() - 8 - 24;
    let mut fingerprint = bytes.clone();
    fingerprint[hints] = 1;
    refused(fingerprint, "a fingerprint without its flag");
    // Two hints, of a saved maximum of 1 (or 2).
    let two = |most: u32| {
        let mut out = bytes[..bytes.len() - 8].to_vec();
        put_u32(&mut out, hints + 12, most);
        put_u32(&mut out, hints + 16, 2);
        for v in [0u32, 0, 8, 2] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&[0; 8]);
        out
    };
    assert!(load_forged(&area, n, two(2)).is_ok());
    refused(two(1), "more hints than the saved maximum");

    let options = IndexOptions::new().with_interval(16).with_hints(8, scarletbook::seek::MAX_HINTS);
    let index = AreaIndex::new(&area, n, options).unwrap();
    let bytes = index.to_bytes();
    assert_eq!(AreaIndex::from_bytes(&area, n, &bytes, usize::MAX).unwrap(), index);
}

/// Small enough for Miri (#465, surviving mutants), reading no sector: saved confirmations
/// (format version 3) are refused with their reserved field set, without the fingerprint
/// flag, none of them, at an LSN outside the area or with `u` past the largest frame
/// number. Loaded within 16 bytes, the lowest of two goes.
#[test]
fn confirmations_at_their_bounds() {
    let (image, area) = harness::seek_area();
    let n = image.sector_count();
    // One confirmation at LSN 0, `u` 0, digest 7, of at most one hint kept.
    let mut one =
        include_bytes!("regressions/seek_index/crash-122027e767ea9c1aba1588f02d41d45af9969961").to_vec();
    one[92] = 1;
    assert_eq!((u32_at(&one, 8), one[14], u32_at(&one, 104), one.len()), (3, 2, 1, 128));
    assert!(AreaIndex::from_bytes(&area, n, &harness::with_checksum(&one), usize::MAX).is_ok());
    let refused = |forged: Vec<u8>, what: &str| {
        let loaded = AreaIndex::from_bytes(&area, n, &harness::with_checksum(&forged), usize::MAX);
        assert!(
            matches!(loaded, Err(Error::InvalidArgument("seek index confirmations invalid"))),
            "{what}: {loaded:?}"
        );
    };
    let mut reserved = one.clone();
    put_u32(&mut reserved, 108, 1);
    refused(reserved, "reserved field set");
    let mut unflagged = one.clone();
    unflagged[14] = 0;
    unflagged[80..88].copy_from_slice(&[0; 8]);
    refused(unflagged, "no fingerprint flag");
    let mut none = one[..112].to_vec();
    put_u32(&mut none, 104, 0);
    refused(none, "no confirmation");
    let mut outside = one.clone();
    put_u32(&mut outside, 112, u32_at(&one, 20) + 1);
    refused(outside, "LSN past the area");
    let mut past = one.clone();
    put_u32(&mut past, 116, MAX_NEXT_ACCEPTABLE);
    refused(past, "u past the largest frame number");

    // Two, of at most two hints kept: within 16 bytes, LSN 1's is kept.
    let mut two = one.clone();
    two[92] = 2;
    put_u32(&mut two, 104, 2);
    for v in [1u32, 0, 8, 0] {
        two.extend_from_slice(&v.to_le_bytes());
    }
    let two = harness::with_checksum(&two);
    assert_eq!(AreaIndex::from_bytes(&area, n, &two, usize::MAX).unwrap().confirmation_count(), 2);
    let loaded = AreaIndex::from_bytes(&area, n, &two, 16).unwrap();
    assert_eq!(loaded.confirmation_count(), 1);
    let saved = loaded.to_bytes();
    assert_eq!(u32_at(&saved, saved.len() - 8 - 16), 1, "the lowest went");
}

/// Small enough for Miri (#465, surviving mutants): indexes built from two images (here
/// the same bytes opened twice), without fingerprints, are not merged, though their
/// checkpoints agree. An index merging a shorter one of its image keeps its malformed
/// sectors (sector 10), unchanged.
#[test]
fn merging_keeps_to_one_image_and_the_farther_frontier() {
    let (mut x, area) = harness::seek_area();
    let (mut y, _) = harness::seek_area();
    let n = x.sector_count();
    let options = IndexOptions::new().with_interval(4);
    let mut a = AreaIndex::new(&area, n, options).unwrap();
    a.extend(&mut x, 1).unwrap();
    let mut b = AreaIndex::new(&area, n, options).unwrap();
    b.extend(&mut y, 1).unwrap();
    assert_eq!(a.to_bytes(), b.to_bytes(), "the same checkpoints");
    let before = a.clone();
    assert!(matches!(a.merge(&b), Err(Error::InvalidArgument("seek indexes of two images"))));
    assert_eq!(a, before);

    a.extend(&mut x, 13).unwrap();
    let mut short = AreaIndex::new(&area, n, options).unwrap();
    short.extend(&mut x, 1).unwrap();
    assert!(short.checkpoint_count() < a.checkpoint_count());
    let bytes = a.to_bytes();
    assert_eq!(u32_at(&bytes, 48), 1, "sector 10 kept");
    a.merge(&short).unwrap();
    assert_eq!(a.to_bytes(), bytes);
}

/// A damage checkpoint as saved: LSN, runs before it, `a`, `c - r` and malformed count
/// (digest 0, no lost stretch).
type DamagePoint = (u32, u32, u32, u32, u64);

/// `plain`, saved bytes of an index without damage record or seek hints, with a damage
/// record of these runs, checkpoints and malformed LSNs, and room for the checksum.
fn with_damage(plain: &[u8], runs: &[(u32, u32)], points: &[DamagePoint], malformed: &[u32]) -> Vec<u8> {
    let mut bytes = plain[..plain.len() - 8].to_vec();
    bytes[14] |= 4;
    for v in [runs.len() as u32, points.len() as u32, malformed.len() as u32, 0] {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    for &(s, e) in runs {
        bytes.extend_from_slice(&[s.to_le_bytes(), e.to_le_bytes()].concat());
    }
    for &(lsn, r, a, back, m) in points {
        for v in [lsn, r, a, back] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes.extend_from_slice(&m.to_le_bytes());
        bytes.extend_from_slice(&[0; 16]);
    }
    for &m in malformed {
        bytes.extend_from_slice(&m.to_le_bytes());
    }
    bytes.extend_from_slice(&[0; 8]);
    bytes
}

/// Small enough for Miri (#465, surviving mutants), reading no sector: forged damage records
/// are refused with a run past the area, empty or reversed, or a checkpoint off the interval's
/// boundaries, repeated, counting the wrong runs, inside a run, with `a` past the largest frame
/// number plus one or decreasing, with its frame under assembly starting inside the last run or
/// before the area, or counting more malformed sectors than lie below it; one at the largest
/// `a`, one whose frame starts at the last run's end, and one counting 4096 malformed sectors,
/// load. Under Miri, without the 4096.
#[test]
fn damage_records_at_their_bounds() {
    let (image, area) = harness::seek_area();
    let n = image.sector_count();
    let plain = AreaIndex::new(&area, n, IndexOptions::new().with_interval(2)).unwrap().to_bytes();
    let end = u32_at(&plain, 20) + 1;
    let load = |runs: &[(u32, u32)], points: &[DamagePoint]| {
        load_forged(&area, n, with_damage(&plain, runs, points, &[]))
    };
    assert!(load(&[(0, 1)], &[(2, 1, 0, 0, 0)]).is_ok());
    assert!(load(&[(0, 1)], &[(2, 1, MAX_NEXT_ACCEPTABLE, 0, 0)]).is_ok());
    // A frame under assembly may start at the last run's end, here sector 1 (2 - 1).
    assert!(load(&[(0, 1)], &[(2, 1, 0, 1, 0)]).is_ok());
    for (runs, points, what) in [
        (&[(0, 1), (end, end + 1)][..], &[(2, 1, 0, 0, 0)][..], "a run past the area"),
        (&[(1, 1)], &[(2, 1, 0, 0, 0)], "an empty run"),
        (&[(1, 0)], &[(2, 1, 0, 0, 0)], "a run ending before it starts"),
        (&[(0, 1)], &[(3, 1, 0, 0, 0)], "off the boundaries"),
        (&[(0, 1)], &[(end, 1, 0, 0, 0)], "past the area"),
        (&[(0, 1)], &[(2, 1, 0, 0, 0), (2, 1, 0, 0, 0)], "repeated"),
        (&[(4, 5)], &[(2, 0, 0, 0, 0)], "after no run"),
        (&[(0, 1)], &[(2, 2, 0, 0, 0)], "counting the wrong runs"),
        (&[(0, 1), (2, 5)], &[(4, 1, 0, 0, 0)], "inside a run"),
        (&[(0, 1)], &[(2, 1, MAX_NEXT_ACCEPTABLE + 1, 0, 0)], "a past the largest"),
        (&[(0, 1)], &[(2, 1, 5, 0, 0), (4, 1, 4, 0, 0)], "a decreasing"),
        // With a valid malformed count (0), a frame starting inside the last run, or before
        // the area's first sector.
        (&[(0, 1)], &[(2, 1, 0, 2, 0)], "a frame starting in the last run"),
        (&[(0, 1)], &[(2, 1, 0, 3, 0)], "a frame starting before the area"),
    ] {
        let loaded = load(runs, points);
        assert!(
            matches!(loaded, Err(Error::InvalidArgument("seek index damage record invalid"))),
            "{what}: {loaded:?}"
        );
    }

    if cfg!(miri) {
        return;
    }
    // In an area of 10 000 sectors at interval 1, a checkpoint at 5000 counting the 4096
    // malformed sectors 1..=4096 below it loads; counting 5001, more than its sectors, with
    // the 4096 kept, it is refused.
    let (_, mut area) = harness::seek_area();
    area.audio_end_lsn = 9_999;
    let n = 10_000;
    let plain = AreaIndex::new(&area, n, IndexOptions::new().with_interval(1)).unwrap().to_bytes();
    let malformed: Vec<u32> = (1..=4096).collect();
    let load =
        |m: u64| load_forged(&area, n, with_damage(&plain, &[(0, 1)], &[(5000, 1, 0, 0, m)], &malformed));
    assert!(load(4096).is_ok());
    let loaded = load(5001);
    assert!(matches!(loaded, Err(Error::InvalidArgument("seek index damage record invalid"))), "{loaded:?}");
}

/// `plain`, saved bytes of an empty index whose interval covers its whole area (one
/// boundary) and without seek hints, made complete: its one checkpoint (`a` 0, nothing
/// before it), an end state at `a` 0 counting `counted` malformed sectors, these malformed
/// LSNs, and room for the checksum.
fn complete_in_one_checkpoint(plain: &[u8], counted: u64, malformed: &[u32]) -> Vec<u8> {
    let mut bytes = plain[..80].to_vec();
    bytes[14] |= 1;
    put_u32(&mut bytes, 36, 1);
    put_u32(&mut bytes, 48, malformed.len() as u32);
    bytes[72..80].copy_from_slice(&counted.to_le_bytes());
    bytes.extend_from_slice(&[0; 24]);
    for &m in malformed {
        bytes.extend_from_slice(&m.to_le_bytes());
    }
    bytes.extend_from_slice(&[0; 8]);
    bytes
}

/// Small enough for Miri (#465, surviving mutants), reading no sector: a complete index's
/// end state counts at most the area's sectors as malformed. In an area of 48 sectors from
/// LSN 16, one counting all 48 (kept) loads, and one counting 49 is refused as an end state,
/// before the malformed LSNs are compared with it. In an area of 10 000 sectors from LSN
/// 10 000, one counting 10 001 with its first 4096 kept, which the LSNs alone would let
/// load, is refused; one counting 10 000 loads. Under Miri, without the 10 000.
#[test]
fn an_end_state_counting_more_malformed_sectors_than_the_area_is_refused() {
    let (image, mut area) = harness::seek_area();
    let n = image.sector_count();
    area.audio_start_lsn = 16;
    let plain = AreaIndex::new(&area, n, IndexOptions::new().with_interval(64)).unwrap().to_bytes();
    let all: Vec<u32> = (16..64).collect();
    let load = |counted: u64| load_forged(&area, n, complete_in_one_checkpoint(&plain, counted, &all));
    let index = load(48).unwrap();
    assert_eq!((index.is_complete(), index.checkpoint_count()), (true, 1));
    let loaded = load(49);
    assert!(matches!(loaded, Err(Error::InvalidArgument("seek index end state invalid"))), "{loaded:?}");

    if cfg!(miri) {
        return;
    }
    let (_, mut area) = harness::seek_area();
    (area.audio_start_lsn, area.audio_end_lsn) = (10_000, 19_999);
    let n = 20_000;
    let plain = AreaIndex::new(&area, n, IndexOptions::new().with_interval(10_000)).unwrap().to_bytes();
    let kept: Vec<u32> = (10_000..10_000 + 4096).collect();
    let load = |counted: u64| load_forged(&area, n, complete_in_one_checkpoint(&plain, counted, &kept));
    assert!(load(10_000).unwrap().is_complete());
    let loaded = load(10_001);
    assert!(matches!(loaded, Err(Error::InvalidArgument("seek index end state invalid"))), "{loaded:?}");
}

// SPDX-License-Identifier: MIT OR Apache-2.0

//! Provisional reading (issue #94; specification 4, 4.2 item 8, sacd-spec `82eac6c`): a
//! cursor that may begin far into an area without reading the sectors before it, only when
//! its caller opts in, with its positions marked provisional.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::cell::Cell;
use std::io::Cursor;
use std::rc::Rc;

use common::hostile::{S, overrun_sector};
use common::{PFrame, Spec, TrackSpec, pack};
use proptest::prelude::*;
use scarletbook::{
    AreaIndex, CursorOptions, Disc, Error, FrameContent, FrameSpan, IndexOptions, ResumedFrom, SeekPolicy,
    Slot, Speculation, SpeculativeOptions, TrackCursor, TrackFrame,
};

fn config() -> ProptestConfig {
    if cfg!(miri) {
        ProptestConfig { cases: 2, failure_persistence: None, ..ProptestConfig::default() }
    } else {
        let cases = std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(64);
        ProptestConfig { cases, ..ProptestConfig::default() }
    }
}

/// A reader that counts the bytes read through it and its read calls.
struct Counting<R> {
    inner: R,
    bytes: Rc<Cell<u64>>,
    calls: Rc<Cell<u64>>,
}

impl<R: std::io::Read> std::io::Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes.set(self.bytes.get() + n as u64);
        self.calls.set(self.calls.get() + 1);
        Ok(n)
    }
}

impl<R: std::io::Seek> std::io::Seek for Counting<R> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// A 2-channel disc of `fs` (in disc order), one track over the play time `playtime`.
fn image(fs: &[PFrame], playtime: u32, before: Vec<[u8; S]>) -> Vec<u8> {
    let mut audio = before;
    audio.extend(pack(fs));
    Spec { channels: 2, playtime, tracks: vec![TrackSpec { start: 0, duration: playtime }], audio }.build()
}

/// DST frames `0..n` of 4 000 to 10 000 bytes, in order: a well-formed area.
fn frames(n: u32) -> Vec<PFrame> {
    (0..n)
        .map(|k| PFrame { number: k, dst: true, data: vec![k as u8; 4000 + (k as usize * 37) % 6000] })
        .collect()
}

fn options() -> SpeculativeOptions {
    SpeculativeOptions::new().with_min_gap_sectors(64)
}

fn read<R: std::io::Read + std::io::Seek>(
    disc: &mut Disc<R>,
    cursor: TrackCursor,
) -> (Vec<TrackFrame>, TrackCursor) {
    let mut it = disc.read_frames(cursor);
    let v = it.by_ref().map(Result::unwrap).collect();
    (v, it.into_cursor())
}

/// Opting in is required: with the default policy no cursor is ever provisional.
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors")]
fn the_default_policy_is_exact() {
    let mut disc = Disc::open(Cursor::new(image(&frames(1000), 1000, Vec::new()))).unwrap();
    assert_eq!(disc.seek_policy(Slot::TwoChannel), SeekPolicy::Exact);
    for first in [0, 400, 999] {
        let c = disc
            .frames_cursor(Slot::TwoChannel, FrameSpan::Range(first, 1000), CursorOptions::new())
            .unwrap();
        let (_, c) = read(&mut disc, c);
        assert_eq!(c.speculation(), Speculation::Exact);
        assert!(!matches!(c.resumed_from(), ResumedFrom::Speculative { .. }));
        assert_eq!(c.claim_lsn(), None);
    }
}

/// On a well-formed area, provisional readings give exactly the positions of a straight
/// read (4.2 item 8, informative: (a) and (b) hold), reading a bounded number of sectors
/// wherever the range lies; they are marked provisional all the same.
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors")]
fn well_formed_areas_read_provisionally_alike() {
    let img = image(&frames(1000), 1000, Vec::new());
    let mut plain = Disc::open(Cursor::new(img.clone())).unwrap();
    let (bytes, calls) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
    let mut disc =
        Disc::open(Counting { inner: Cursor::new(img), bytes: bytes.clone(), calls: calls.clone() }).unwrap();
    disc.set_seek_policy(Slot::TwoChannel, SeekPolicy::Speculative(options())).unwrap();
    let mut costs = Vec::new();
    for first in (100..1000).step_by(97) {
        let end = (first + 14).min(1000);
        let c = plain
            .frames_cursor(Slot::TwoChannel, FrameSpan::Range(first, end), CursorOptions::new())
            .unwrap();
        let (want, _) = read(&mut plain, c);
        let (b0, c0) = (bytes.get(), calls.get());
        let c =
            disc.frames_cursor(Slot::TwoChannel, FrameSpan::Range(first, end), CursorOptions::new()).unwrap();
        assert!(matches!(c.speculation(), Speculation::Pending { lsn: 0, .. }), "chosen on the first read");
        let (got, c) = read(&mut disc, c);
        assert_eq!(got, want, "first {first}");
        let ResumedFrom::Speculative { lsn, probes, .. } = c.resumed_from() else {
            panic!("first {first}: {:?}", c.resumed_from())
        };
        assert!(
            matches!(c.speculation(), Speculation::Pending { lsn: l, first: f, .. } if l == lsn && f == first)
        );
        assert_eq!(c.claim_lsn(), Some(lsn));
        let sectors = (bytes.get() - b0) / S as u64;
        costs.push((first, probes, calls.get() - c0, sectors));
        // Probes of at most 32 sectors, then the range's own sectors and a chunk.
        assert!(sectors <= u64::from(probes) * 32 + 64 + 32, "first {first}: {sectors} sectors");
        // The search, then one read sized to the range (#123), and rarely one more.
        assert!(calls.get() - c0 <= u64::from(probes) + 2, "first {first}: {:?}", costs.last());
    }
    println!("first, probes, read calls, sectors: {costs:?}");
}

/// Small enough for Miri (#465): each builder sets its own field and keeps the others.
#[test]
fn builders_keep_every_field() {
    let o = SpeculativeOptions::new()
        .with_min_gap_sectors(7)
        .with_probe_sectors(3)
        .with_max_probes(5)
        .with_exact_when_suspect(true);
    assert_eq!((o.min_gap_sectors, o.probe_sectors, o.max_probes, o.exact_when_suspect), (7, 3, 5, true));
}

/// `max_probes` caps the probes of each search: a reading that would need more starts
/// exactly instead, or provisionally from what the probes found; the positions are a
/// straight read's either way.
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors; builders_keep_every_field covers the option")]
fn max_probes_caps_each_search() {
    let img = image(&frames(1000), 1000, Vec::new());
    let mut plain = Disc::open(Cursor::new(img.clone())).unwrap();
    let mut disc = Disc::open(Cursor::new(img)).unwrap();
    assert_eq!(options().with_max_probes(2).max_probes, 2);
    disc.set_seek_policy(Slot::TwoChannel, SeekPolicy::Speculative(options().with_max_probes(2))).unwrap();
    let mut most = Vec::new();
    for first in (100..1000).step_by(97) {
        let end = (first + 14).min(1000);
        let c = plain
            .frames_cursor(Slot::TwoChannel, FrameSpan::Range(first, end), CursorOptions::new())
            .unwrap();
        let (want, _) = read(&mut plain, c);
        let c =
            disc.frames_cursor(Slot::TwoChannel, FrameSpan::Range(first, end), CursorOptions::new()).unwrap();
        let (got, c) = read(&mut disc, c);
        assert_eq!(got, want, "first {first}");
        if let ResumedFrom::Speculative { probes, .. } = c.resumed_from() {
            assert!(probes <= 2, "first {first}: {probes} probes");
            most.push(probes);
        }
    }
    // Speculative readings were made, and some of them used every probe allowed.
    assert!(!most.is_empty(), "no reading was speculative");
    assert_eq!(most.iter().max(), Some(&2), "{most:?}");
}

/// A frame numbered within the range, accepted before `L`, makes the provisional reading
/// differ at a position the specification fills, not only at missing ones (4.2 item 8,
/// informative): below `a*` positions can differ whether or not they are missing; from
/// `a*` on they are exact.
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors")]
fn below_a_star_any_position_can_differ() {
    // Frames 0..100, then frame 505 (another one), then 101..1000: a straight read accepts
    // the early 505, so positions 101..=504 are missing, 505 holds the early frame, and a
    // is 506 from there (a* = 506 for a provisional reading starting past it).
    let mut fs = frames(1000);
    fs.insert(100, PFrame { number: 505, dst: true, data: vec![0xEE; 3000] });
    let img = image(&fs, 1000, Vec::new());
    let mut plain = Disc::open(Cursor::new(img.clone())).unwrap();
    let mut disc = Disc::open(Cursor::new(img)).unwrap();
    disc.set_seek_policy(Slot::TwoChannel, SeekPolicy::Speculative(options())).unwrap();
    let c = plain.frames_cursor(Slot::TwoChannel, FrameSpan::Range(300, 600), CursorOptions::new()).unwrap();
    let (want, _) = read(&mut plain, c);
    let c = disc.frames_cursor(Slot::TwoChannel, FrameSpan::Range(300, 600), CursorOptions::new()).unwrap();
    let (got, c) = read(&mut disc, c);
    assert!(matches!(c.resumed_from(), ResumedFrom::Speculative { .. }));
    let differ: Vec<u32> = got.iter().zip(&want).filter(|(g, w)| g != w).map(|(g, _)| g.number).collect();
    // Missing positions the provisional reading fills...
    assert!(differ.contains(&300) && want[0].content == FrameContent::Missing);
    // ... and position 505, which the specification fills with the early frame.
    assert!(differ.contains(&505));
    assert!(!matches!(want[205].content, FrameContent::Missing));
    // From a* = 506 on, exact.
    assert!(differ.iter().all(|&n| n < 506), "{differ:?}");
}

/// The malformed sectors of a provisional reading are those it processes from `L`
/// (4.4.5 item 5), and it says so.
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors")]
fn counts_begin_at_l() {
    let img = image(&frames(1000), 1000, vec![overrun_sector(); 3]);
    let mut plain = Disc::open(Cursor::new(img.clone())).unwrap();
    let mut disc = Disc::open(Cursor::new(img)).unwrap();
    disc.set_seek_policy(Slot::TwoChannel, SeekPolicy::Speculative(options())).unwrap();
    let c = plain.frames_cursor(Slot::TwoChannel, FrameSpan::Range(700, 705), CursorOptions::new()).unwrap();
    let (want, p) = read(&mut plain, c);
    let c = disc.frames_cursor(Slot::TwoChannel, FrameSpan::Range(700, 705), CursorOptions::new()).unwrap();
    let (got, c) = read(&mut disc, c);
    assert_eq!(got, want);
    assert_eq!((p.malformed_sectors(), p.warnings().len()), (3, 3));
    assert_eq!((c.malformed_sectors(), c.warnings().len()), (0, 0));
    assert!(c.claim_lsn().is_some());
}

/// The policy is per handle: a clone starts with a copy, and changing one leaves the
/// other; near the start, or near a checkpoint of the index, the exact start is kept.
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors")]
fn policy_per_handle_and_exact_when_near() {
    let img: std::sync::Arc<[u8]> = image(&frames(1000), 1000, Vec::new()).into();
    let mut disc = Disc::open(scarletbook::ReadAtReader::new(img)).unwrap();
    disc.set_seek_policy(Slot::TwoChannel, SeekPolicy::Speculative(options())).unwrap();
    let mut clone = disc.clone();
    assert_eq!(clone.seek_policy(Slot::TwoChannel), disc.seek_policy(Slot::TwoChannel));
    clone.set_seek_policy(Slot::TwoChannel, SeekPolicy::Exact).unwrap();
    assert!(matches!(disc.seek_policy(Slot::TwoChannel), SeekPolicy::Speculative(_)));
    let c = clone.frames_cursor(Slot::TwoChannel, FrameSpan::Range(900, 910), CursorOptions::new()).unwrap();
    assert_eq!(read(&mut clone, c).1.speculation(), Speculation::Exact);
    // Near the start: exact.
    let c = disc.frames_cursor(Slot::TwoChannel, FrameSpan::Range(5, 10), CursorOptions::new()).unwrap();
    assert_eq!(read(&mut disc, c).1.speculation(), Speculation::Exact);
    // With a complete index: exact, from it.
    disc.enable_seek_index(Slot::TwoChannel, IndexOptions::new()).unwrap();
    while !disc.extend_seek_index(Slot::TwoChannel, 1 << 20).unwrap() {}
    let c = disc.frames_cursor(Slot::TwoChannel, FrameSpan::Range(900, 910), CursorOptions::new()).unwrap();
    let (_, c) = read(&mut disc, c);
    assert_eq!(c.speculation(), Speculation::Exact);
    assert!(matches!(c.resumed_from(), ResumedFrom::Checkpoint { .. }));
    // No such area.
    assert!(disc.set_seek_policy(Slot::Multichannel, SeekPolicy::Exact).is_err());
}

/// A caller-kept form, with and without an index.
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors")]
fn caller_kept_form() {
    let img = image(&frames(1000), 1000, Vec::new());
    let mut plain = Disc::open(Cursor::new(img.clone())).unwrap();
    let mut disc = Disc::open(Cursor::new(img)).unwrap();
    let area = disc.toc().areas[0].clone();
    let n = disc.toc().sectors;
    let c = plain.frames_cursor(Slot::TwoChannel, FrameSpan::Range(800, 820), CursorOptions::new()).unwrap();
    let (want, _) = read(&mut plain, c);
    let index = AreaIndex::new(&area, n, IndexOptions::new()).unwrap();
    for index in [None, Some(&index)] {
        let with = CursorOptions::new().with_policy(SeekPolicy::Speculative(options()));
        let with = index.map_or(with, |i| with.with_index(i));
        let c = TrackCursor::open_range(&area, 800, 820, n, with).unwrap();
        let (got, c) = read(&mut disc, c);
        assert_eq!(got, want);
        assert!(matches!(c.resumed_from(), ResumedFrom::Speculative { .. }));
    }
    let mut other = area.clone();
    other.slot = Slot::Multichannel;
    let index = AreaIndex::new(&other, n, IndexOptions::new()).unwrap();
    assert!(
        TrackCursor::open_range(
            &area,
            800,
            820,
            n,
            CursorOptions::new().with_index(&index).with_policy(SeekPolicy::Speculative(options()))
        )
        .is_err()
    );
}

/// A reader that fails every read past `limit` bytes.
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

/// A read error while choosing `L` is reported, and ends the cursor.
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors")]
fn a_read_error_while_choosing_is_reported() {
    let img = image(&frames(1000), 1000, Vec::new());
    let limit = ((common::AUDIO_LSN + 600) * S) as u64;
    let mut disc = Disc::open(FailsPast { inner: Cursor::new(img), limit }).unwrap();
    disc.set_seek_policy(Slot::TwoChannel, SeekPolicy::Speculative(options())).unwrap();
    let c = disc.frames_cursor(Slot::TwoChannel, FrameSpan::Range(900, 910), CursorOptions::new()).unwrap();
    let mut it = disc.read_frames(c);
    assert!(matches!(it.next(), Some(Err(scarletbook::Error::Io(_)))));
    assert!(it.next().is_none());
}

proptest! {
    #![proptest_config(config())]

    /// On hostile streams, a provisional cursor never panics, reads a bounded number of
    /// sectors to choose `L`, returns positions in order, and every frame it returns is a
    /// complete frame of the image (one a straight read of the whole area delivers or
    /// discards; here: one of the stored frame list or a frame number below the play time).
    #[test]
    #[cfg_attr(miri, ignore = "reads many sectors")]
    fn hostile_streams_read_provisionally(
        audio in common::hostile::stream(),
        a in 0.0f64..1.0,
        gap in 0u64..64,
    ) {
        let playtime = (7 * audio.len() as u32).min(300);
        let img = Spec { channels: 2, playtime, tracks: vec![TrackSpec { start: 0, duration: 1 }], audio }.build();
        let mut disc = Disc::open(Cursor::new(img)).unwrap();
        let options = SpeculativeOptions::new().with_min_gap_sectors(gap);
        disc.set_seek_policy(Slot::TwoChannel, SeekPolicy::Speculative(options)).unwrap();
        let first = (a * f64::from(playtime - 1)) as u32;
        let c = disc.frames_cursor(Slot::TwoChannel, FrameSpan::Range(first, playtime), CursorOptions::new()).unwrap();
        let (got, c) = read(&mut disc, c);
        prop_assert_eq!(got.len() as u32, playtime - first);
        for (i, f) in got.iter().enumerate() {
            prop_assert_eq!(f.number, first + i as u32);
        }
        if let ResumedFrom::Speculative { probes, .. } = c.resumed_from() {
            prop_assert!(probes <= 48);
        }
    }
}

/// An exact cursor continued from a provisional one does not take its counts, which begin
/// at its `L`: until it reads, it reports a scan that has read nothing (4.4.5 items 4 and
/// 5).
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors")]
fn an_exact_continuation_of_a_provisional_cursor_takes_no_counts() {
    let mut audio = pack(&frames(1000));
    let mid = audio.len() / 2;
    audio.insert(mid, overrun_sector());
    let img =
        Spec { channels: 2, playtime: 1000, tracks: vec![TrackSpec { start: 0, duration: 1000 }], audio }
            .build();
    let mut disc = Disc::open(Cursor::new(img)).unwrap();
    disc.enable_seek_index(Slot::TwoChannel, IndexOptions::new()).unwrap();
    disc.set_seek_policy(Slot::TwoChannel, SeekPolicy::Speculative(options())).unwrap();
    let c = disc.frames_cursor(Slot::TwoChannel, FrameSpan::Range(480, 520), CursorOptions::new()).unwrap();
    let (_, prev) = read(&mut disc, c);
    assert!(matches!(prev.speculation(), Speculation::Pending { .. }));
    assert_eq!(prev.malformed_sectors(), 1, "counted from L");
    while !disc.extend_seek_index(Slot::TwoChannel, 1 << 20).unwrap() {}
    let next = disc.continue_range_frames(prev, Slot::TwoChannel, 900, 910).unwrap();
    assert_eq!(next.speculation(), Speculation::Exact);
    assert_eq!(next.claim_lsn(), None);
    assert_eq!((next.malformed_sectors(), next.warnings().len()), (0, 0));
    // Once it reads, the counts of a scan from the first sector.
    let (_, next) = read(&mut disc, next);
    assert_eq!((next.malformed_sectors(), next.claim_lsn()), (1, None));
}

/// Frame numbers that decrease between the sectors a search reads make its provisional
/// reading suspect (4.2 item 8, sacd-spec `eafaaba`), an informative mark; a well-formed area
/// gives none; asked to, the cursor reads such a range exactly instead.
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors")]
fn decreasing_frame_numbers_are_suspect() {
    let well_formed = image(&frames(1000), 1000, Vec::new());
    // Frames 1, 0, 3, 2, ...: neighbouring sectors' first records decrease.
    let swapped: Vec<PFrame> = frames(1000)
        .into_iter()
        .map(|mut f| {
            f.number ^= 1;
            f
        })
        .collect();
    let hostile = image(&swapped, 1000, Vec::new());
    let mut suspects = Vec::new();
    for (img, policy) in [
        (&well_formed, options()),
        (&hostile, options()),
        (&hostile, options().with_exact_when_suspect(true)),
    ] {
        let mut disc = Disc::open(Cursor::new(img.clone())).unwrap();
        disc.set_seek_policy(Slot::TwoChannel, SeekPolicy::Speculative(policy)).unwrap();
        let mut marks = Vec::new();
        for first in (100..1000).step_by(97) {
            let c = disc
                .frames_cursor(Slot::TwoChannel, FrameSpan::Range(first, first + 10), CursorOptions::new())
                .unwrap();
            let (_, c) = read(&mut disc, c);
            let provisional = matches!(c.resumed_from(), ResumedFrom::Speculative { .. });
            assert!(provisional || c.suspect().is_none(), "only provisional readings");
            marks.push((provisional, c.suspect()));
        }
        suspects.push(marks);
    }
    assert!(suspects[0].iter().all(|m| m.0 && m.1.is_none()), "well-formed: {:?}", suspects[0]);
    assert!(
        suspects[1].iter().any(|m| m.1 == Some(scarletbook::Suspect::FrameNumbersDecrease)),
        "{:?}",
        suspects[1]
    );
    // Read exactly instead where the search saw them decrease.
    let exact = suspects[2].iter().filter(|m| !m.0).count();
    assert!(exact > 0 && suspects[2].iter().all(|m| m.1.is_none()), "{:?}", suspects[2]);
}

/// A provisional cursor of frames 800..820, read to the end, made from `index` if given.
fn provisional_cursor<R: std::io::Read + std::io::Seek>(
    disc: &mut Disc<R>,
    index: Option<&AreaIndex>,
) -> TrackCursor {
    let area = disc.toc().areas[0].clone();
    let with = CursorOptions::new().with_policy(SeekPolicy::Speculative(options()));
    let with = index.map_or(with, |i| with.with_index(i));
    let c = TrackCursor::open_range(&area, 800, 820, disc.toc().sectors, with).unwrap();
    let (_, c) = read(disc, c);
    assert!(matches!(c.speculation(), Speculation::Pending { .. }), "{:?}", c.speculation());
    c
}

/// A provisional cursor's reading and seek hints are taken only by an index of its area and
/// image size, and, for a cursor made from an index, of that index's interval (#476): any
/// other refuses it, unchanged, and leaves the cursor as it was, so that its own index takes
/// and settles the reading. A cursor made without an index is taken as before.
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors")]
fn absorb_refuses_a_provisional_cursor_of_another_index() {
    let img = image(&frames(1000), 1000, Vec::new());
    let mut disc = Disc::open(Cursor::new(img)).unwrap();
    let area = disc.toc().areas[0].clone();
    let n = disc.toc().sectors;
    let mut other = area.clone();
    other.slot = Slot::Multichannel;
    let fresh = || AreaIndex::new(&area, n, IndexOptions::new()).unwrap();
    let made_from = fresh();
    // Each target, and whether it takes a cursor made without an index, and one made with.
    let rows = [
        ("same area, same interval", fresh(), [true, true]),
        (
            "same area, interval 7",
            AreaIndex::new(&area, n, IndexOptions::new().with_interval(7)).unwrap(),
            [true, false],
        ),
        ("another area", AreaIndex::new(&other, n, IndexOptions::new()).unwrap(), [false, false]),
        ("another image size", AreaIndex::new(&area, n + 1, IndexOptions::new()).unwrap(), [false, false]),
    ];
    for (name, target, takes) in rows {
        for (with_index, takes) in [(false, takes[0]), (true, takes[1])] {
            let mut target = target.clone();
            let mut c = provisional_cursor(&mut disc, with_index.then_some(&made_from));
            let r = target.absorb(&mut c);
            let at = format!("{name}, made with an index: {with_index}");
            if takes {
                assert!(r.is_ok(), "{at}: {r:?}");
                assert_eq!(target.pending_claim_count(), 1, "{at}");
                // Only a cursor made from an index records seek hints.
                assert_eq!(target.hint_count() > 0, with_index, "{at}");
                continue;
            }
            assert!(matches!(r, Err(Error::InvalidArgument(_))), "{at}: {r:?}");
            assert_eq!((target.pending_claim_count(), target.hint_count()), (0, 0), "{at}");
            // The wrong index settles nothing.
            let _ = target.verify(disc.image_mut());
            assert!(matches!(c.speculation(), Speculation::Pending { .. }), "{at}");
            // The cursor is as it was: its own index takes the reading and settles it.
            let mut own = fresh();
            own.absorb(&mut c).unwrap();
            assert_eq!(own.pending_claim_count(), 1, "{at}");
            assert_eq!(own.hint_count() > 0, with_index, "{at}");
            while !own.extend(disc.image_mut(), 1 << 20).unwrap() {}
            assert!(matches!(c.speculation(), Speculation::Confirmed { .. }), "{at}: {:?}", c.speculation());
        }
    }
}

/// A provisional cursor that read another image than an index's is refused with the
/// documented error (#476), every time it is absorbed, and the index takes nothing.
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors")]
fn absorb_refuses_a_provisional_cursor_of_another_image() {
    let img = image(&frames(1000), 1000, Vec::new());
    let mut disc = Disc::open(Cursor::new(img.clone())).unwrap();
    let mut another = Disc::open(Cursor::new(img)).unwrap();
    let area = disc.toc().areas[0].clone();
    let mut index = AreaIndex::new(&area, disc.toc().sectors, IndexOptions::new()).unwrap();
    // The index is of `disc`'s image from now on.
    index.extend(disc.image_mut(), 64).unwrap();
    for made_from in [None, Some(index.clone())] {
        let mut c = provisional_cursor(&mut another, made_from.as_ref());
        let before = (index.pending_claim_count(), index.hint_count());
        // Refused once, which stops its recording, and again after that.
        for _ in 0..2 {
            assert!(matches!(index.absorb(&mut c), Err(Error::InvalidArgument(_))));
            assert_eq!((index.pending_claim_count(), index.hint_count()), before);
        }
        let mut own = AreaIndex::new(&area, another.toc().sectors, IndexOptions::new()).unwrap();
        own.absorb(&mut c).unwrap();
        assert_eq!(own.pending_claim_count(), 1);
        assert_eq!(own.hint_count() > 0, made_from.is_some());
    }
}

/// The disc's own index takes and settles provisional readings as before (#476): those of
/// its cursors, and that of a cursor made from a caller's index of another interval, read
/// through the disc.
#[test]
#[cfg_attr(miri, ignore = "reads thousands of sectors")]
fn the_discs_index_settles_provisional_readings() {
    let img = image(&frames(1000), 1000, Vec::new());
    let mut disc = Disc::open(Cursor::new(img)).unwrap();
    let area = disc.toc().areas[0].clone();
    disc.enable_seek_index(Slot::TwoChannel, IndexOptions::new().with_interval(7)).unwrap();
    disc.set_seek_policy(Slot::TwoChannel, SeekPolicy::Speculative(options())).unwrap();
    let c = disc.frames_cursor(Slot::TwoChannel, FrameSpan::Range(800, 820), CursorOptions::new()).unwrap();
    let (_, own) = read(&mut disc, c);
    assert!(matches!(own.speculation(), Speculation::Pending { .. }), "{:?}", own.speculation());
    let caller = AreaIndex::new(&area, disc.toc().sectors, IndexOptions::new()).unwrap();
    let foreign = provisional_cursor(&mut disc, Some(&caller));
    assert_eq!(disc.seek_index(Slot::TwoChannel).unwrap().pending_claim_count(), 2);
    while !disc.extend_seek_index(Slot::TwoChannel, 1 << 20).unwrap() {}
    assert!(matches!(own.speculation(), Speculation::Confirmed { .. }), "{:?}", own.speculation());
    assert!(matches!(foreign.speculation(), Speculation::Confirmed { .. }), "{:?}", foreign.speculation());
}

/// The refusal of #476 on an area small enough for Miri: an index of another area refuses a
/// provisional reading made without an index, taking nothing, and the index of its area then
/// takes it and settles it.
#[test]
fn a_small_provisional_reading_is_refused_by_another_area() {
    // Frames of 2500 bytes: the provisional search needs an area of more than a few sectors.
    let n = 40;
    let fs: Vec<PFrame> =
        (0..n).map(|k| PFrame { number: k, dst: true, data: vec![k as u8 ^ 0x33; 2500] }).collect();
    let mut disc = Disc::open(Cursor::new(image(&fs, n, Vec::new()))).unwrap();
    let area = disc.toc().areas[0].clone();
    let sectors = disc.toc().sectors;
    let with = CursorOptions::new().with_policy(SeekPolicy::Speculative(options().with_min_gap_sectors(16)));
    let c = TrackCursor::open_range(&area, 36, 40, sectors, with).unwrap();
    let (_, mut c) = read(&mut disc, c);
    assert!(matches!(c.speculation(), Speculation::Pending { .. }), "{:?}", c.speculation());
    let mut other = area.clone();
    other.slot = Slot::Multichannel;
    let mut wrong = AreaIndex::new(&other, sectors, IndexOptions::new()).unwrap();
    assert!(matches!(wrong.absorb(&mut c), Err(Error::InvalidArgument(_))));
    assert_eq!((wrong.pending_claim_count(), wrong.hint_count()), (0, 0));
    let mut own = AreaIndex::new(&area, sectors, IndexOptions::new()).unwrap();
    own.absorb(&mut c).unwrap();
    assert_eq!(own.pending_claim_count(), 1);
    while !own.extend(disc.image_mut(), 64).unwrap() {}
    assert!(matches!(c.speculation(), Speculation::Confirmed { .. }), "{:?}", c.speculation());
}

/// What counts as a provisional reading for the refusal of #476, on an area small enough
/// for Miri, for a cursor made from an index without seek hints (#465): unread, it holds
/// none, and an index of another interval takes it; after one frame, its reading is refused
/// there though it holds no provisional checkpoints; once its own index has taken the
/// reading, nothing is left to refuse.
#[test]
fn provisional_readings_are_refused_only_while_held() {
    let n = 40;
    let fs: Vec<PFrame> =
        (0..n).map(|k| PFrame { number: k, dst: true, data: vec![k as u8 ^ 0x33; 2500] }).collect();
    let mut disc = Disc::open(Cursor::new(image(&fs, n, Vec::new()))).unwrap();
    let area = disc.toc().areas[0].clone();
    let sectors = disc.toc().sectors;
    let options_k = |k| IndexOptions::new().with_interval(k).with_hints(0, 0);
    let made_from = AreaIndex::new(&area, sectors, options_k(scarletbook::seek::DEFAULT_INTERVAL)).unwrap();
    let mut other = AreaIndex::new(&area, sectors, options_k(7)).unwrap();
    let with = CursorOptions::new()
        .with_policy(SeekPolicy::Speculative(options().with_min_gap_sectors(16)))
        .with_index(&made_from);
    let mut c = TrackCursor::open_range(&area, 36, 40, sectors, with).unwrap();
    other.absorb(&mut c).unwrap();
    let mut it = disc.read_frames(c);
    it.next().unwrap().unwrap();
    let mut c = it.into_cursor();
    assert!(matches!(c.speculation(), Speculation::Pending { .. }), "{:?}", c.speculation());
    assert!(matches!(other.absorb(&mut c), Err(Error::InvalidArgument(_))));
    assert_eq!(other.pending_claim_count(), 0);
    let mut own = made_from.clone();
    own.absorb(&mut c).unwrap();
    assert_eq!((own.pending_claim_count(), own.hint_count()), (1, 0));
    other.absorb(&mut c).unwrap();
    assert_eq!(other.pending_claim_count(), 0);
}

/// A provisional cursor made without an index whose reading its own index already took, then
/// read on past a boundary of the default interval (#465): its provisional checkpoints alone
/// are still a provisional reading for the refusal of #476, so an index of another area
/// refuses it, and its own index then takes them.
#[test]
fn provisional_checkpoints_alone_are_refused_by_another_area() {
    let n = 60;
    let fs: Vec<PFrame> =
        (0..n).map(|k| PFrame { number: k, dst: true, data: vec![k as u8 ^ 0x5A; 6000] }).collect();
    let mut disc = Disc::open(Cursor::new(image(&fs, n, Vec::new()))).unwrap();
    let area = disc.toc().areas[0].clone();
    let sectors = disc.toc().sectors;
    let with = CursorOptions::new().with_policy(SeekPolicy::Speculative(options().with_min_gap_sectors(16)));
    let c = TrackCursor::open_range(&area, 40, n, sectors, with).unwrap();
    let mut it = disc.read_frames(c);
    it.next().unwrap().unwrap();
    let mut c = it.into_cursor();
    let mut own = AreaIndex::new(&area, sectors, IndexOptions::new()).unwrap();
    own.absorb(&mut c).unwrap();
    assert_eq!(own.pending_claim_count(), 1);
    let (_, mut c) = read(&mut disc, c);
    let mut other = area.clone();
    other.slot = Slot::Multichannel;
    let mut wrong = AreaIndex::new(&other, sectors, IndexOptions::new()).unwrap();
    assert!(matches!(wrong.absorb(&mut c), Err(Error::InvalidArgument(_))));
    own.absorb(&mut c).unwrap();
    assert_eq!(own.pending_claim_count(), 1);
}

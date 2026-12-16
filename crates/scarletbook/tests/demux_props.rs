// SPDX-License-Identifier: MIT OR Apache-2.0

//! Property tests of audio sector demultiplexing and track timelines.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;
#[path = "common/dst_enc.rs"]
mod dst_enc;
mod harness;

use std::io::Cursor;

use common::{PFrame, Spec, TrackSpec, pack};
use proptest::prelude::*;
use scarletbook::audio::FRAME_BYTES_PER_CHANNEL;
use scarletbook::{CursorOptions, Demuxer, Disc, FrameContent, FrameKind, FrameSpan, Slot};

fn config() -> ProptestConfig {
    if cfg!(miri) {
        ProptestConfig { cases: 2, failure_persistence: None, ..ProptestConfig::default() }
    } else {
        // PROPTEST_CASES, if set, overrides the default number of cases.
        let cases = std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(128);
        ProptestConfig { cases, ..ProptestConfig::default() }
    }
}

/// Frames with strictly increasing numbers; DST frames of 1 to 12 000 bytes, plain frames
/// of exactly C x 4704 bytes.
fn frames(channels: u8) -> impl Strategy<Value = Vec<PFrame>> {
    let plain = usize::from(channels) * FRAME_BYTES_PER_CHANNEL;
    proptest::collection::vec(
        (0u32..4, any::<bool>(), 1usize..12_000, any::<u8>()),
        0..if cfg!(miri) { 3 } else { 12 },
    )
    .prop_map(move |v| {
        let mut n = 0;
        v.into_iter()
            .map(|(gap, dst, len, seed)| {
                n += gap;
                let len = if dst { len } else { plain };
                let data = (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect();
                let f = PFrame { number: n, dst, data };
                n += 1;
                f
            })
            .collect()
    })
}

fn demux_all(channels: u8, sectors: &[[u8; 2048]]) -> Vec<PFrame> {
    let mut d = Demuxer::new(channels);
    let mut out = Vec::new();
    for s in sectors {
        assert!(!d.push_sector(s), "packer produced a malformed sector");
        while let Some(f) = d.pop() {
            out.push(PFrame { number: f.number, dst: f.kind == FrameKind::Dst, data: f.data });
        }
    }
    d.finish();
    while let Some(f) = d.pop() {
        out.push(PFrame { number: f.number, dst: f.kind == FrameKind::Dst, data: f.data });
    }
    out
}

proptest! {
    #![proptest_config(config())]

    /// Packing frames into sectors and demultiplexing them gives the frames back.
    #[test]
    fn pack_then_demux_round_trips((channels, fs) in (1u8..=2).prop_flat_map(|c| (Just(c), frames(c)))) {
        let sectors = pack(&fs);
        prop_assert_eq!(demux_all(channels, &sectors), fs);
    }

    /// Arbitrary sector bytes: invariants of the harness hold.
    #[test]
    #[cfg_attr(miri, ignore = "slow under Miri")]
    fn arbitrary_sectors(channels in any::<u8>(), data in proptest::collection::vec(any::<u8>(), 0..8 * 2048)) {
        let mut input = vec![channels];
        input.extend_from_slice(&data);
        harness::demux(&input);
    }

    /// A track's timeline holds exactly its accepted frames, with gaps missing.
    #[test]
    #[cfg_attr(miri, ignore = "slow under Miri")]
    fn track_timeline(fs in frames(2), start in 0u32..20, duration in 1u32..20) {
        let sectors = pack(&fs);
        let spec = Spec {
            channels: 2,
            playtime: start + duration,
            tracks: vec![TrackSpec { start, duration }],
            audio: if sectors.is_empty() { vec![[0u8; 2048]] } else { sectors },
        };
        let capacity = 7 * spec.audio.len() as u32;
        let mut disc = Disc::open(Cursor::new(spec.build())).unwrap();
        let result = disc.track_frames(Slot::TwoChannel, 1);
        if start + duration > capacity {
            prop_assert!(result.is_err());
            return Ok(());
        }
        let got: Vec<_> = result.unwrap().map(Result::unwrap).collect();
        prop_assert_eq!(got.len() as u32, duration);
        for (i, tf) in got.iter().enumerate() {
            let t = start + i as u32;
            prop_assert_eq!(tf.number, t);
            match fs.iter().find(|f| f.number == t) {
                Some(f) if f.dst => prop_assert_eq!(&tf.content, &FrameContent::Dst(f.data.clone())),
                Some(f) => prop_assert_eq!(&tf.content, &FrameContent::Dsd(f.data.clone())),
                None => prop_assert_eq!(&tf.content, &FrameContent::Missing),
            }
        }
    }
}

/// The missing-frame count follows the frames returned, with or without `parallel`
/// (which decodes ahead of the caller).
#[test]
fn counts_follow_returned_frames() {
    let spec = Spec {
        channels: 2,
        playtime: 12,
        tracks: vec![TrackSpec { start: 0, duration: 12 }],
        audio: vec![[0u8; 2048]; 2],
    };
    let mut disc = Disc::open(Cursor::new(spec.build())).unwrap();
    let mut audio = disc.track_audio(Slot::TwoChannel, 1).unwrap();
    for returned in 1..=12u64 {
        let frame = audio.next().unwrap().unwrap();
        assert_eq!(frame.status, scarletbook::FrameStatus::Missing);
        assert_eq!(audio.missing_frames(), returned);
    }
    assert!(audio.next().is_none());
    assert_eq!(audio.missing_frames(), 12);
}

/// A reader that counts the bytes read through it.
struct Counting<R> {
    inner: R,
    read: std::rc::Rc<std::cell::Cell<u64>>,
}

impl<R: std::io::Read> std::io::Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.set(self.read.get() + n as u64);
        Ok(n)
    }
}

impl<R: std::io::Seek> std::io::Seek for Counting<R> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// Three consecutive tracks over 12 plain frames.
fn three_track_disc() -> (Vec<u8>, usize) {
    let frames: Vec<PFrame> = (0..12u32)
        .map(|n| PFrame { number: n, dst: false, data: vec![n as u8; 2 * FRAME_BYTES_PER_CHANNEL] })
        .collect();
    let audio = pack(&frames);
    let sectors = audio.len();
    let spec = Spec {
        channels: 2,
        playtime: 12,
        tracks: vec![
            TrackSpec { start: 0, duration: 4 },
            TrackSpec { start: 4, duration: 4 },
            TrackSpec { start: 8, duration: 4 },
        ],
        audio,
    };
    (spec.build(), sectors)
}

fn decode_all<R: std::io::Read + std::io::Seek>(
    disc: &mut Disc<R>,
    cursor: scarletbook::TrackAudioCursor,
) -> (Vec<scarletbook::AudioFrame>, scarletbook::TrackAudioCursor) {
    let mut audio = disc.read_track_audio(cursor);
    let frames = audio.by_ref().map(Result::unwrap).collect();
    (frames, audio.into_cursor())
}

#[test]
#[cfg_attr(miri, ignore = "decodes several tracks")]
fn continuing_reads_each_audio_sector_once() {
    let (img, audio_sectors) = three_track_disc();
    let read = std::rc::Rc::new(std::cell::Cell::new(0));
    let mut disc = Disc::open(Counting { inner: Cursor::new(img.clone()), read: read.clone() }).unwrap();

    // Fresh cursors: each track rescans from the area's first sector.
    let start = read.get();
    let mut fresh = Vec::new();
    for n in 1..=3 {
        let c = disc.audio_cursor(Slot::TwoChannel, FrameSpan::Track(n), CursorOptions::new()).unwrap();
        fresh.push(decode_all(&mut disc, c).0);
    }
    let fresh_bytes = read.get() - start;

    // One cursor continued from track to track.
    let start = read.get();
    let mut continued = Vec::new();
    let mut cursor = disc.audio_cursor(Slot::TwoChannel, FrameSpan::Track(1), CursorOptions::new()).unwrap();
    for n in 1..=3 {
        if n > 1 {
            cursor = disc.continue_track_audio(cursor, Slot::TwoChannel, n).unwrap();
        }
        let (frames, back) = decode_all(&mut disc, cursor);
        continued.push(frames);
        cursor = back;
    }
    let continued_bytes = read.get() - start;

    assert_eq!(continued, fresh);
    assert!(continued.iter().flatten().all(|f| f.status == scarletbook::FrameStatus::Dsd));
    assert_eq!(continued_bytes, (audio_sectors * 2048) as u64, "each audio sector read exactly once");
    assert!(fresh_bytes > continued_bytes);
}

#[test]
#[cfg_attr(miri, ignore = "decodes several tracks")]
fn continuing_backwards_rescans_with_the_same_result() {
    let (img, _) = three_track_disc();
    let mut disc = Disc::open(Cursor::new(img)).unwrap();
    let c3 = disc.audio_cursor(Slot::TwoChannel, FrameSpan::Track(3), CursorOptions::new()).unwrap();
    let (_, after3) = decode_all(&mut disc, c3);
    // Track 1 starts before the cursor's position: a fresh scan, same frames.
    let c1 = disc.continue_track_audio(after3, Slot::TwoChannel, 1).unwrap();
    let (back, _) = decode_all(&mut disc, c1);
    let fresh1 = disc.audio_cursor(Slot::TwoChannel, FrameSpan::Track(1), CursorOptions::new()).unwrap();
    assert_eq!(back, decode_all(&mut disc, fresh1).0);
}

/// A sector whose single packet runs past its end (specification 4, 4.4.3 item 1).
fn overrun_sector() -> [u8; 2048] {
    let mut s = [0u8; 2048];
    s[0] = 1 << 5; // one packet record, no frame records
    s[1..3].copy_from_slice(&((2u16 << 11) | 2047).to_be_bytes()); // audio, 2047 bytes from offset 3
    s
}

#[test]
fn malformed_sector_is_reported_with_its_lsn() {
    let mut audio = vec![[0u8; 2048]; 3];
    audio[1] = overrun_sector();
    let spec = Spec { channels: 2, playtime: 1, tracks: vec![TrackSpec { start: 0, duration: 1 }], audio };
    let mut disc = Disc::open(Cursor::new(spec.build())).unwrap();
    let mut frames = disc.area_frames(Slot::TwoChannel).unwrap();
    assert!(frames.by_ref().all(|f| f.is_ok()));
    assert_eq!(frames.malformed_sectors(), 1);
    let w = frames.warnings();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0].code, scarletbook::WarningCode::AudioSectorMalformed);
    assert_eq!(w[0].slot, Some(Slot::TwoChannel));
    assert_eq!(w[0].lsn, Some(common::AUDIO_LSN as u32 + 1));
    assert_eq!(w[0].track, None);
}

#[test]
#[cfg_attr(miri, ignore = "processes thousands of sectors")]
fn malformed_warnings_are_capped_with_a_full_count() {
    let n = scarletbook::audio::MAX_MALFORMED_WARNINGS + 4;
    let spec = Spec {
        channels: 2,
        playtime: 1,
        tracks: vec![TrackSpec { start: 0, duration: 1 }],
        audio: vec![overrun_sector(); n],
    };
    let mut disc = Disc::open(Cursor::new(spec.build())).unwrap();
    let mut frames = disc.area_frames(Slot::TwoChannel).unwrap();
    frames.by_ref().for_each(drop);
    assert_eq!(frames.malformed_sectors(), n as u64);
    assert_eq!(frames.warnings().len(), scarletbook::audio::MAX_MALFORMED_WARNINGS);
    // The kept warnings are the first ones, in processing order.
    assert_eq!(frames.warnings()[0].lsn, Some(common::AUDIO_LSN as u32));
}

/// Specification 4, 4.4.5 item 1: a reader that stops early does not warn for sectors it
/// did not process.
#[test]
#[cfg_attr(miri, ignore = "decodes several frames")]
fn early_stop_does_not_report_unprocessed_sectors() {
    let frames: Vec<PFrame> = (0..3u32)
        .map(|n| PFrame { number: n, dst: false, data: vec![7; 2 * FRAME_BYTES_PER_CHANNEL] })
        .collect();
    let mut audio = pack(&frames);
    audio.push(overrun_sector());
    let spec = Spec { channels: 2, playtime: 3, tracks: vec![TrackSpec { start: 0, duration: 1 }], audio };
    let mut disc = Disc::open(Cursor::new(spec.build())).unwrap();
    let mut track = disc.track_audio(Slot::TwoChannel, 1).unwrap();
    assert_eq!(track.by_ref().count(), 1);
    assert_eq!(track.malformed_sectors(), 0);
    assert!(track.warnings().is_empty());
    // A whole-area scan does reach it.
    let mut all = disc.area_frames(Slot::TwoChannel).unwrap();
    all.by_ref().for_each(drop);
    assert_eq!(all.warnings().len(), 1);
}

/// Decodes up to `limit` frames of a cursor (all if `None`), returning them and the cursor.
fn take_frames<R: std::io::Read + std::io::Seek>(
    disc: &mut Disc<R>,
    cursor: scarletbook::TrackAudioCursor,
    limit: Option<usize>,
) -> (Vec<scarletbook::AudioFrame>, scarletbook::TrackAudioCursor) {
    let mut audio = disc.read_track_audio(cursor);
    let frames = audio.by_ref().take(limit.unwrap_or(usize::MAX)).map(Result::unwrap).collect();
    (frames, audio.into_cursor())
}

/// A disc of 40 frames' play time with the given frames and tracks; padded so that the
/// area's capacity (7 frames per sector) covers every track.
fn timeline_disc(fs: &[PFrame], tracks: &[(u32, u32)]) -> Vec<u8> {
    let mut audio = pack(fs);
    audio.resize(audio.len().max(6), [0u8; 2048]);
    Spec {
        channels: 2,
        playtime: 40,
        tracks: tracks.iter().map(|&(start, duration)| TrackSpec { start, duration }).collect(),
        audio,
    }
    .build()
}

proptest! {
    #![proptest_config(config())]

    /// Continuing one cursor through tracks in any order (gaps, overlaps, zero-length,
    /// backwards), stopping each after some frames, gives exactly the frames of a fresh
    /// cursor per track.
    #[test]
    #[cfg_attr(miri, ignore = "decodes many frames")]
    fn continuation_equals_fresh_scans(
        fs in frames(2),
        tracks in proptest::collection::vec((0u32..30, 0u32..10), 1..6),
        stops in proptest::collection::vec(proptest::option::of(0usize..6), 6),
    ) {
        let mut disc = Disc::open(Cursor::new(timeline_disc(&fs, &tracks))).unwrap();
        let mut cursor: Option<scarletbook::TrackAudioCursor> = None;
        for (i, stop) in (1..=tracks.len() as u32).zip(stops) {
            if disc.check_track(Slot::TwoChannel, i).is_err() {
                continue;
            }
            let fresh_cursor = disc.audio_cursor(Slot::TwoChannel, FrameSpan::Track(i), CursorOptions::new()).unwrap();
            let (fresh, _) = take_frames(&mut disc, fresh_cursor, stop);
            let next = match cursor.take() {
                Some(prev) => disc.continue_track_audio(prev, Slot::TwoChannel, i).unwrap(),
                None => disc.audio_cursor(Slot::TwoChannel, FrameSpan::Track(i), CursorOptions::new()).unwrap(),
            };
            let (continued, back) = take_frames(&mut disc, next, stop);
            prop_assert_eq!(continued, fresh, "track {}", i);
            cursor = Some(back);
        }
    }
}

/// Both master TOC slots point at the same area TOC (valid, specification 3.1): two areas
/// with the same audio range, which a cursor must still treat as different areas.
#[test]
#[cfg_attr(miri, ignore = "decodes several tracks")]
fn continuation_into_another_area_rescans() {
    let fs: Vec<PFrame> = (0..8u32)
        .map(|n| PFrame { number: n, dst: false, data: vec![n as u8; 2 * FRAME_BYTES_PER_CHANNEL] })
        .collect();
    let mut img = timeline_disc(&fs, &[(0, 4), (4, 4)]);
    for lsn in [510usize, 520, 530] {
        img[lsn * 2048 + 72..lsn * 2048 + 76].copy_from_slice(&540u32.to_be_bytes());
        img[lsn * 2048 + 86..lsn * 2048 + 88].copy_from_slice(&6u16.to_be_bytes());
    }
    let mut disc = Disc::open(Cursor::new(img)).unwrap();
    assert_eq!(disc.toc().areas.len(), 2);
    let c = disc.audio_cursor(Slot::TwoChannel, FrameSpan::Track(2), CursorOptions::new()).unwrap();
    let (_, after) = take_frames(&mut disc, c, None);
    // Track 1 of the other slot starts at frame 0, before the cursor: but even a later
    // start in another area must not reuse the state; compare with a fresh cursor.
    let continued = disc.continue_track_audio(after, Slot::Multichannel, 1).unwrap();
    let (got, _) = take_frames(&mut disc, continued, None);
    let fresh = disc.audio_cursor(Slot::Multichannel, FrameSpan::Track(1), CursorOptions::new()).unwrap();
    assert_eq!(got, take_frames(&mut disc, fresh, None).0);
}

/// A reader that fails every read while `fail` is set.
struct Flaky {
    inner: Cursor<Vec<u8>>,
    fail: std::rc::Rc<std::cell::Cell<bool>>,
}

impl std::io::Read for Flaky {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.fail.get() {
            return Err(std::io::Error::other("injected failure"));
        }
        self.inner.read(buf)
    }
}

impl std::io::Seek for Flaky {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

#[test]
#[cfg_attr(miri, ignore = "decodes several tracks")]
fn continuation_after_a_read_error_rescans() {
    let fs: Vec<PFrame> = (0..8u32)
        .map(|n| PFrame { number: n, dst: false, data: vec![n as u8; 2 * FRAME_BYTES_PER_CHANNEL] })
        .collect();
    let fail = std::rc::Rc::new(std::cell::Cell::new(false));
    let img = timeline_disc(&fs, &[(0, 4), (4, 4)]);
    let mut disc = Disc::open(Flaky { inner: Cursor::new(img), fail: fail.clone() }).unwrap();
    let c = disc.audio_cursor(Slot::TwoChannel, FrameSpan::Track(1), CursorOptions::new()).unwrap();
    fail.set(true);
    let mut audio = disc.read_track_audio(c);
    assert!(matches!(audio.next(), Some(Err(scarletbook::Error::Io(_)))));
    let failed = audio.into_cursor();
    fail.set(false);
    let continued = disc.continue_track_audio(failed, Slot::TwoChannel, 2).unwrap();
    let (got, _) = take_frames(&mut disc, continued, None);
    let fresh = disc.audio_cursor(Slot::TwoChannel, FrameSpan::Track(2), CursorOptions::new()).unwrap();
    let (want, _) = take_frames(&mut disc, fresh, None);
    assert_eq!(got, want);
    assert!(got.iter().all(|f| f.status == scarletbook::FrameStatus::Dsd));
}

#[test]
#[cfg_attr(miri, ignore = "decodes several tracks")]
fn a_cursor_never_reads_another_image() {
    // Two discs with the same layout but different audio.
    let make = |fill: u8| {
        let fs: Vec<PFrame> = (0..8u32)
            .map(|n| PFrame {
                number: n,
                dst: false,
                data: vec![fill ^ n as u8; 2 * FRAME_BYTES_PER_CHANNEL],
            })
            .collect();
        Disc::open(Cursor::new(timeline_disc(&fs, &[(0, 4), (4, 4)]))).unwrap()
    };
    let (mut x, mut y) = (make(0x10), make(0x20));
    let cx = x.audio_cursor(Slot::TwoChannel, FrameSpan::Track(1), CursorOptions::new()).unwrap();
    let (_, after) = take_frames(&mut x, cx, None);
    // Through Disc: the other disc is detected and scanned afresh.
    let continued = y.continue_track_audio(after, Slot::TwoChannel, 2).unwrap();
    let (got, _) = take_frames(&mut y, continued, None);
    let fresh = y.audio_cursor(Slot::TwoChannel, FrameSpan::Track(2), CursorOptions::new()).unwrap();
    assert_eq!(got, take_frames(&mut y, fresh, None).0);
    // Through the cursor alone (which cannot see images): reading another image is refused.
    let cx = x.audio_cursor(Slot::TwoChannel, FrameSpan::Track(1), CursorOptions::new()).unwrap();
    let (_, after) = take_frames(&mut x, cx, None);
    let area = y.toc().areas[0].clone();
    let raw = after.continue_to(&area, &area.tracks[1], y.toc().sectors).unwrap();
    let mut audio = y.read_track_audio(raw);
    assert!(matches!(audio.next(), Some(Err(scarletbook::Error::InvalidArgument(_)))));
}

/// With `parallel`, a pool of `threads` threads, whose windows (16 positions per thread)
/// are shorter than the tracks below, so that positions are demultiplexed ahead and DST
/// frames decoded on the pool ahead of the caller (a one-thread pool decodes one group of
/// frames at a time on the calling thread).
#[cfg(feature = "parallel")]
fn small_pool(threads: usize) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap()
}

/// Up to 80 frames, mostly DST, at positions below 200: enough DST frames per window for
/// several jobs to be on the pool at once.
#[cfg(feature = "parallel")]
fn dense_frames() -> impl Strategy<Value = Vec<PFrame>> {
    proptest::collection::btree_map(0u32..200, (0u8..4, 1usize..3000, any::<u8>()), 0..80).prop_map(|m| {
        m.into_iter()
            .map(|(number, (kind, len, seed))| {
                let dst = kind != 0;
                let len = if dst { len } else { 2 * FRAME_BYTES_PER_CHANNEL };
                let data = (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect();
                PFrame { number, dst, data }
            })
            .collect()
    })
}

#[cfg(feature = "parallel")]
proptest! {
    #![proptest_config(config())]

    /// As `continuation_equals_fresh_scans`, with tracks of several windows each, stopped
    /// anywhere: whatever was demultiplexed ahead and not returned, continuing gives the
    /// frames of a fresh cursor.
    #[test]
    #[cfg_attr(miri, ignore = "decodes many frames")]
    fn continuation_across_batches_equals_fresh_scans(
        threads in 1usize..=3,
        fs in dense_frames(),
        tracks in proptest::collection::vec((0u32..120, 0u32..80), 1..6),
        stops in proptest::collection::vec(proptest::option::of(0usize..80), 6),
    ) {
        let mut audio = pack(&fs);
        // Capacity (7 frames per sector) for every track.
        audio.resize(audio.len().max(30), [0u8; 2048]);
        let spec = Spec {
            channels: 2,
            playtime: 200,
            tracks: tracks.iter().map(|&(start, duration)| TrackSpec { start, duration }).collect(),
            audio,
        };
        let mut disc = Disc::open(Cursor::new(spec.build())).unwrap();
        small_pool(threads).install(|| {
            let mut cursor: Option<scarletbook::TrackAudioCursor> = None;
            for (i, stop) in (1..=tracks.len() as u32).zip(stops) {
                if disc.check_track(Slot::TwoChannel, i).is_err() {
                    continue;
                }
                let fresh_cursor = disc.audio_cursor(Slot::TwoChannel, FrameSpan::Track(i), CursorOptions::new()).unwrap();
                let (fresh, _) = take_frames(&mut disc, fresh_cursor, stop);
                let next = match cursor.take() {
                    Some(prev) => disc.continue_track_audio(prev, Slot::TwoChannel, i).unwrap(),
                    None => disc.audio_cursor(Slot::TwoChannel, FrameSpan::Track(i), CursorOptions::new()).unwrap(),
                };
                let (continued, back) = take_frames(&mut disc, next, stop);
                prop_assert_eq!(continued, fresh, "track {}", i);
                cursor = Some(back);
            }
            Ok(())
        })?;
    }
}

/// A reader that fails every read reaching past `limit` bytes.
#[cfg(feature = "parallel")]
struct FailsPast {
    inner: Cursor<Vec<u8>>,
    limit: u64,
}

#[cfg(feature = "parallel")]
impl std::io::Read for FailsPast {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.inner.position() + buf.len() as u64 > self.limit {
            return Err(std::io::Error::other("injected failure"));
        }
        self.inner.read(buf)
    }
}

#[cfg(feature = "parallel")]
impl std::io::Seek for FailsPast {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// With positions demultiplexed and decoded ahead of the caller, a read error is still reported after
/// exactly the frames before it, the counts follow the frames returned, and the cursor
/// then ends.
#[cfg(feature = "parallel")]
#[test]
#[cfg_attr(miri, ignore = "decodes many frames")]
fn read_error_after_batches_follows_its_frames() {
    // 200 positions: every third one a DST frame (of arbitrary bytes, decoded or found
    // invalid), the others missing; then a read error in the middle of the area.
    let fs: Vec<PFrame> = (0..200u32)
        .filter(|n| n % 3 == 0)
        .map(|n| PFrame { number: n, dst: true, data: vec![n as u8 | 0x80; 3000] })
        .collect();
    let spec = Spec {
        channels: 2,
        playtime: 220,
        tracks: vec![TrackSpec { start: 0, duration: 200 }, TrackSpec { start: 200, duration: 20 }],
        audio: pack(&fs),
    };
    let img = spec.build();
    let limit = ((common::AUDIO_LSN + spec.audio.len() / 2) * 2048) as u64;
    let open = || Disc::open(FailsPast { inner: Cursor::new(img.clone()), limit }).unwrap();
    // The positions before the error, without decoding.
    let mut disc = open();
    let before = disc.track_frames(Slot::TwoChannel, 1).unwrap().take_while(Result::is_ok).count();
    assert!((50..180).contains(&before), "{before}");
    for threads in [1, 2, 4] {
        let mut disc = open();
        small_pool(threads).install(|| {
            let mut audio = disc.track_audio(Slot::TwoChannel, 1).unwrap();
            let (mut missing, mut invalid) = (0, 0);
            for n in 0..before {
                let f = audio.next().unwrap().unwrap();
                assert_eq!(f.number, n as u32);
                missing += u64::from(f.status == scarletbook::FrameStatus::Missing);
                invalid += u64::from(matches!(f.status, scarletbook::FrameStatus::Invalid(_)));
                assert_eq!((audio.missing_frames(), audio.invalid_dst_frames()), (missing, invalid));
            }
            assert!(matches!(audio.next(), Some(Err(scarletbook::Error::Io(_)))));
            assert!(audio.next().is_none());
            assert_eq!((audio.missing_frames(), audio.invalid_dst_frames()), (missing, invalid));
        });
    }
}

/// Valid DST frames mixed with plain DSD and missing positions, decoded on the calling
/// thread (one `lanes()` group at a time): each DST frame decodes to the encoder's signal,
/// plain frames pass through, and missing positions are filled, in timeline order, for a
/// track over all positions and for tracks starting and ending inside a group.
#[test]
#[cfg_attr(miri, ignore = "decodes full frames")]
fn calling_thread_groups_mix_dst_dsd_and_missing() {
    let fl = FRAME_BYTES_PER_CHANNEL;
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    // Position n: missing if n % 5 == 3, plain if n % 4 == 1, otherwise DST.
    let mut fs = Vec::new();
    let mut want: Vec<(scarletbook::FrameStatus, Vec<u8>)> = Vec::new();
    for n in 0..30u32 {
        if n % 5 == 3 {
            want.push((scarletbook::FrameStatus::Missing, vec![0x69; 2 * fl]));
        } else if n % 4 == 1 {
            let data: Vec<u8> = (0..2 * fl).map(|_| next() as u8).collect();
            fs.push(PFrame { number: n, dst: false, data: data.clone() });
            want.push((scarletbook::FrameStatus::Dsd, data));
        } else {
            let signal: Vec<Vec<u8>> = (0..2).map(|_| (0..fl).map(|_| next() as u8).collect()).collect();
            let coefs: Vec<i32> =
                (0..1 + next() as usize % 64).map(|_| (next() % 512) as i32 - 256).collect();
            let frame = dst_enc::encode_simple(&signal, &coefs, &[7, 90, 128], &[false, false]);
            fs.push(PFrame { number: n, dst: true, data: frame });
            want.push((scarletbook::FrameStatus::Decoded, dst_enc::interleave(&signal)));
        }
    }
    let tracks = [(0u32, 30u32), (1, 6), (7, 3), (11, 13)];
    let mut audio = pack(&fs);
    audio.resize(audio.len().max(6), [0u8; 2048]);
    let image = Spec {
        channels: 2,
        playtime: 30,
        tracks: tracks.iter().map(|&(start, duration)| TrackSpec { start, duration }).collect(),
        audio,
    }
    .build();
    let run = || {
        let mut disc = Disc::open(Cursor::new(image.clone())).unwrap();
        for (t, &(start, duration)) in tracks.iter().enumerate() {
            let got: Vec<_> =
                disc.track_audio(Slot::TwoChannel, t as u32 + 1).unwrap().map(Result::unwrap).collect();
            assert_eq!(got.len(), duration as usize, "track {}", t + 1);
            for (i, f) in got.iter().enumerate() {
                let n = start as usize + i;
                assert_eq!(f.number, n as u32);
                assert_eq!(f.status, want[n].0, "track {}, position {n}", t + 1);
                assert!(f.data == want[n].1, "track {}, position {n}: audio differs", t + 1);
            }
        }
    };
    #[cfg(feature = "parallel")]
    small_pool(1).install(run);
    #[cfg(not(feature = "parallel"))]
    run();
}

/// The DSD-to-PCM checks of the fuzz harness (`harness::pcm`) on inputs it selects: every
/// rate (and an invalid one), cutoff (and an invalid one), neighbour case, run length and
/// split, gains in and out of range, and channel bytes from 0 to 7; and on its seeds.
#[test]
#[cfg_attr(miri, ignore = "converts dozens of frames")]
fn pcm_cases_of_the_harness() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut bytes = vec![0u8; 11 * FRAME_BYTES_PER_CHANNEL];
    for b in &mut bytes {
        x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        *b = (x >> 56) as u8;
    }
    for (i, a) in (0..=255u8).step_by(5).enumerate() {
        let channels = [0, 1, 2, 5, 6, 7][i % 6];
        let gain = [0, 119, 239, 240, 241, 242, 244, 246, 247, 255][i % 10];
        let shape = (i * 7) as u8;
        let mut input = vec![channels];
        input.extend_from_slice(&bytes);
        input.extend_from_slice(&[shape, gain, a]);
        harness::pcm_select(&mut input);
        let case = harness::demux_case(&input).expect("selected");
        assert_eq!(case.frames.len() % (usize::from(case.channels) * FRAME_BYTES_PER_CHANNEL), 0);
        assert!(harness::pcm_case(&input).is_none(), "taken once");
    }
    for seed in harness::pcm_seeds() {
        assert!(harness::demux_case(&seed).is_some());
    }
    let mut input = vec![0u8; 4 + FRAME_BYTES_PER_CHANNEL];
    let selected = (0..=u16::MAX)
        .filter(|i| {
            input[1..3].copy_from_slice(&i.to_le_bytes());
            harness::pcm_case(&input).is_some()
        })
        .count();
    assert!((4..=40).contains(&selected), "{selected} of 65 536 selected");
}

/// A frame delivered: its number, its data length and its `lost_from`.
type Delivered = (u32, usize, Option<u32>);

/// Pushes `sectors`, with the one at `unreadable` (if any) given as unreadable, and returns
/// the frames delivered as (number, data length, lost_from), with the malformed count and
/// the lost stretch still open at the end.
fn demux_with(
    channels: u8,
    sectors: &[[u8; 2048]],
    unreadable: Option<usize>,
) -> (Vec<Delivered>, u64, Option<u32>) {
    let mut d = Demuxer::new(channels);
    let mut out = Vec::new();
    for (i, s) in sectors.iter().enumerate() {
        if Some(i) == unreadable {
            d.push_unreadable();
        } else {
            d.push_sector(s);
        }
        while let Some(f) = d.pop() {
            out.push((f.number, f.data.len(), f.lost_from));
        }
    }
    d.finish();
    while let Some(f) = d.pop() {
        out.push((f.number, f.data.len(), f.lost_from));
    }
    (out, d.malformed_sectors(), d.lost_from())
}

/// One DST audio sector with at most one audio packet of `len` bytes: starting frame
/// `start` (its number and its count of sectors, the frame record's low 5 bits of byte 3)
/// if given, otherwise continuing the frame under assembly (specification 4, 4.4.3).
fn dst_sector(start: Option<(u32, u8)>, len: usize) -> [u8; 2048] {
    let mut s = [0u8; 2048];
    let f = u8::from(start.is_some());
    s[0] = 1 | (f << 2) | (1 << 5);
    let w = (u16::from(start.is_some()) << 15) | (2 << 11) | len as u16;
    s[1..3].copy_from_slice(&w.to_be_bytes());
    let mut pos = 3;
    if let Some((number, sectors)) = start {
        let (m, sec, fr) = (number / 4500, number / 75 % 60, number % 75);
        s[3..7].copy_from_slice(&[m as u8, sec as u8, fr as u8, sectors << 2]);
        pos = 7;
    }
    s[pos..pos + len].fill(0x5A);
    s
}

/// A DST frame that grows past MAX_FRAME_BYTES over its sectors is discarded at the sector
/// that would take it past, which is malformed; the next frame is delivered (4.4.3).
#[test]
fn a_frame_past_the_maximum_is_discarded() {
    // Frame 0: 34 packets of 2 000 bytes, 68 000 in all; frame 1: one of 10.
    let mut sectors = vec![dst_sector(Some((0, 31)), 2000)];
    sectors.extend((0..33).map(|_| dst_sector(None, 2000)));
    sectors.push(dst_sector(Some((1, 1)), 10));
    let (frames, malformed, _) = demux_with(2, &sectors, None);
    assert_eq!(frames, vec![(1, 10, None)]);
    assert_eq!(malformed, 1, "only the sector that took frame 0 past the maximum");
    // Frame 0 at exactly 65 536 bytes (2 000 + 31 x 2 000 + 1 536, 33 sectors where its
    // record counts 32) is not past the maximum: no sector is malformed, and the frame is
    // discarded at the next frame's start for its sector count.
    let mut sectors = vec![dst_sector(Some((0, 31)), 2000)];
    sectors.extend((0..31).map(|_| dst_sector(None, 2000)));
    sectors.push(dst_sector(None, 1536));
    sectors.push(dst_sector(Some((1, 1)), 10));
    let (frames, malformed, _) = demux_with(2, &sectors, None);
    assert_eq!(frames, vec![(1, 10, None)]);
    assert_eq!(malformed, 0, "a frame of exactly the maximum is not malformed");
}

/// An unreadable sector (`Demuxer::push_unreadable`, #435) loses the frames it holds part
/// of, still delivers a frame completed before it, and opens a lost stretch from the next
/// acceptable number, which the next frame delivered carries (or `lost_from` keeps, at the
/// end). Frames 0 to 4 of 3 000 bytes fill 8 sectors.
#[test]
fn unreadable_sectors_lose_the_frames_they_hold() {
    let fs: Vec<PFrame> =
        (0..5u32).map(|n| PFrame { number: n, dst: true, data: vec![n as u8; 3000] }).collect();
    let sectors = pack(&fs);
    assert_eq!(sectors.len(), 8);
    let all: Vec<_> = (0..5).map(|n| (n, 3000, None)).collect();
    assert_eq!(demux_with(2, &sectors, None), (all, 0, None));
    // Sector 1 holds the end of frame 0 and the start of frame 1: both are lost, and frame
    // 2 is the first delivered after the stretch from 0.
    let (frames, malformed, open) = demux_with(2, &sectors, Some(1));
    assert_eq!(frames, vec![(2, 3000, Some(0)), (3, 3000, None), (4, 3000, None)]);
    assert_eq!((malformed, open), (0, None), "an unreadable sector is not malformed");
    // Sector 2: frame 0 was complete before it and is delivered; 1 and 2 are lost.
    let (frames, _, _) = demux_with(2, &sectors, Some(2));
    assert_eq!(frames, vec![(0, 3000, None), (3, 3000, Some(1)), (4, 3000, None)]);
    // Sector 6 holds frame 4, the last: the stretch from 4 is still open at the end.
    let (frames, _, open) = demux_with(2, &sectors, Some(6));
    assert_eq!(frames, all_but(&[4]));
    assert_eq!(open, Some(4));
}

fn all_but(lost: &[u32]) -> Vec<Delivered> {
    (0..5).filter(|n| !lost.contains(n)).map(|n| (n, 3000, None)).collect()
}

/// Small enough for Miri (#465): frame numbers come from a frame record's minutes, seconds
/// and frames (specification 4, 4.4.3); numbers past one minute (4 500 frames) and past 60
/// minutes (up to 255:59:74) are delivered as stored, for plain and DST frames.
#[test]
fn frame_numbers_past_one_minute() {
    for dst in [false, true] {
        let numbers = [4_499, 4_500, 4_576, 270_074, 1_151_999];
        let fs: Vec<PFrame> = numbers
            .iter()
            .map(|&number| PFrame { number, dst, data: vec![number as u8; 2 * FRAME_BYTES_PER_CHANNEL] })
            .collect();
        let (frames, malformed, _) = demux_with(2, &pack(&fs), None);
        let got: Vec<u32> = frames.iter().map(|f| f.0).collect();
        assert_eq!(got, numbers, "dst {dst}");
        assert_eq!(malformed, 0);
    }
}

/// An unreadable sector between two frames, the first complete before it: the first is
/// delivered, and the next accepted frame is the stretch's start, so nothing is lost and it
/// carries no stretch (4.5 item 1: frames accepted are numbered at least its start).
#[test]
fn a_stretch_that_loses_nothing_is_not_reported() {
    let sectors = [
        dst_sector(Some((0, 1)), 100),
        [0; 2048],
        dst_sector(Some((1, 1)), 100),
        dst_sector(Some((2, 1)), 100),
    ];
    let (frames, malformed, open) = demux_with(2, &sectors, Some(1));
    assert_eq!(frames, vec![(0, 100, None), (1, 100, None), (2, 100, None)]);
    assert_eq!((malformed, open), (0, None));
}

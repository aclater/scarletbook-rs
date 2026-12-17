// SPDX-License-Identifier: MIT OR Apache-2.0

//! Seeking within an area: saved reading state, so that a frame range far into an area
//! does not need a scan of the area from its first audio sector (issue #68).
//!
//! # Why an index
//!
//! The frames a range holds depend on every audio sector before it: the next acceptable
//! frame number `a` (specification 4, 4.5) is one more than the largest number of any
//! complete frame delivered so far, and a single sector anywhere before the range can
//! raise it past every frame of the range (4.5 item 2). A reader that has not read that
//! sector cannot tell the two images apart, so no exact reader can seek a first time
//! without reading the area up to the range. What it can do is keep the state of that
//! read: an [`AreaIndex`] holds the reading state of an area every `K` sectors
//! ([`IndexOptions::interval`]) from its first audio sector up to the index's
//! **frontier**. A cursor that starts from it resumes at the last checkpoint whose `a` is
//! at most the range's first frame, rebuilds the frame under assembly there, and reads
//! on as a scan from the first sector would: the frames, statuses, counts and warnings it
//! returns are exactly those of such a scan; only its reads and log lines differ.
//!
//! # Building one
//!
//! An index is built by reading: a cursor made from an index
//! ([`crate::CursorOptions::with_index`])
//! records a checkpoint each time its scan crosses a boundary past the index's frontier,
//! and [`AreaIndex::absorb`] takes those checkpoints into the index. Each audio sector is
//! then read at most once per index for building it, and once the frontier lies past a
//! range, opening that range reads at most `W + K` sectors before the sectors of its own
//! frames (`W` = 32, unless the frame under assembly there is longer and
//! does not fit the inline budget).
//!
//! # Trust
//!
//! An index is the reading state of one area of one image. It is keyed by the area (slot,
//! audio sector range, channel count) and the image's sector count, and a cursor refuses
//! an index of another key. Each checkpoint also holds a digest (64-bit FNV-1a) of the
//! sector at its LSN, which a cursor resuming there compares with that sector when it
//! reads it (it reads it anyway), before it returns anything: on a mismatch it discards
//! the index, logs a warning and scans from the first sector ([`ResumedFrom::Discarded`]).
//!
//! What that digest catches: an index of another image of the same size and layout, or of
//! an image changed since, whenever the checkpoint's own sector differs (with a 2^-64
//! chance of missing it). What it does not: a change only in the other sectors before the
//! checkpoint, which can change the reading state there without changing that sector (the
//! replayed sectors and the stored frame under assembly are not checked either); and a
//! cursor that reads nothing at all (a range wholly past the last accepted frame of a
//! complete index), which has no sector to compare. An index is thus **trusted for correctness and validated for safety**, like
//! the image itself: [`AreaIndex::from_bytes`] checks every bound and invariant before it
//! allocates, so that hostile bytes give an error, never a panic or an unbounded
//! allocation, but an index forged to pass those checks can make a cursor return other
//! frames than the image holds (still within the bounds of any read).
//!
//! # Unreadable sectors
//!
//! A scan that meets sectors marked unreadable ([`crate::UnreadableSectors`], #435) has
//! other state past them than the checkpoints hold, so a cursor never resumes from a
//! checkpoint at or after a marked sector. Instead an index also keeps a **damage record**
//! (#441): the state of a scan from the first sector that met marked sectors (its next
//! acceptable frame number, frame under assembly, malformed count and the lost stretch open
//! there) at the boundaries past the first of them, each keyed by the unreadable runs that
//! scan processed before it. A cursor starts at the latest such checkpoint whose `a` is
//! at most the range's first frame and before which (and at which) the sectors marked are
//! exactly those runs (#443: those checkpoints form a prefix, which ends where the marks
//! and the runs first differ), when that checkpoint lies past the usable one of the
//! index's own. It then returns what a scan from the first sector with these marks
//! returns, on any image; with other marks before every such checkpoint, the record is
//! not used. The record grows as cursors read past the marks, or ahead of them
//! ([`AreaIndex::extend_past_marks`]), is replaced by a scan that met other marks, and is
//! saved with the index ([`AreaIndex::to_bytes`]; [`AreaIndex::without_damage`] drops it).
//! A continued cursor ([`crate::Disc::continue_range_frames`] and the like) opens its
//! range from the record, rather than reading on, when that starts it further on.
//!
//! # Specification
//!
//! Beginning at a checkpoint is specification 4, 4.2 item 7 (sacd-spec `da6b900`): the
//! frame under assembly there is the one processing from the first sector leaves (stored,
//! or rebuilt by replaying from the sector it started in), and the cursor begins with the
//! checkpoint's next acceptable frame number, the scan's own, which is at most the range's
//! first frame `u`; 4.5 item 6 gives why that is exact. Malformed counts and warnings
//! include those the earlier pass found (4.4.5 item 4), and replayed sectors are not
//! reported again (4.4.5 item 2). Specification 7, 7.1 items 2 and 3 bound the memory and
//! the passes.

mod damage;
mod persist;

pub(crate) use damage::{DamageCandidates, DamageRecorder, DamageStart};

use std::io::{Read, Seek};

use crate::audio::{
    AreaCursor, AreaKey, FrameKind, MAX_FRAME_BYTES, MAX_MALFORMED_WARNINGS, audio_sector_range,
};
use crate::error::Error;
use crate::image::{Image, SECTOR_SIZE};
use crate::log::sb_log;
use crate::toc::Area;

/// Default checkpoint interval `K` in sectors.
pub const DEFAULT_INTERVAL: u32 = 64;

/// Largest checkpoint interval `K` in sectors.
pub const MAX_INTERVAL: u32 = 65_536;

/// Default bound on the bytes of frames under assembly an index stores (1 MiB).
pub const DEFAULT_INLINE_BUDGET: usize = 1 << 20;

/// Most sectors a resume replays to rebuild the frame under assembly, `W`, unless that
/// frame does not fit the inline budget.
///
/// On well-formed images a frame spans at most 31 sectors (a DST frame's sector count,
/// specification 4, 4.3.3; a plain frame at most `ceil(6 x 4704 / 2045) + 1 = 15`), so a
/// checkpoint never stores a frame's bytes. A hostile frame may be spread over any number
/// of sectors; a checkpoint whose frame under assembly started more than `W` sectors
/// before it stores the frame's bytes (at most [`MAX_FRAME_BYTES`]) while the index's
/// inline budget lasts, and is replayed from the frame's first sector otherwise.
///
/// Not part of the public API: a tuning value of the seek index, not covered by semantic
/// versioning. It may change or go in any release.
#[doc(hidden)]
pub const REPLAY_SECTORS: u64 = 32;

/// Options of an [`AreaIndex`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct IndexOptions {
    /// The checkpoint interval `K` in sectors, 1 to [`MAX_INTERVAL`]: the index holds
    /// about `24` bytes per `K` audio sectors, and a resume reads at most `K` sectors
    /// past its checkpoint before the range's first frame is known.
    pub interval: u32,
    /// The most bytes of frames under assembly the index stores, over all its checkpoints
    /// (frames spread over more sectors than a checkpoint replays); 0 stores none. A cursor
    /// made from the index may hold as much again while it records. Saved indexes keep at
    /// most 4 GiB of it.
    pub inline_budget: usize,
    /// Seek hints ([`AreaIndex#seek-hints`]): a sample is recorded at least this many
    /// frames after the one before. Default [`DEFAULT_HINT_SPACING`]; 0 records none.
    pub hint_spacing: u32,
    /// The most seek hints kept, at most [`MAX_HINTS`]; past it, those closest (in frames)
    /// to the hint before them are dropped. Default [`DEFAULT_MAX_HINTS`] (8 bytes each, saved and in memory).
    /// An index loaded with [`AreaIndex::from_bytes`] keeps at most its `max_inline_budget / 8`.
    pub max_hints: usize,
}

impl Default for IndexOptions {
    fn default() -> Self {
        IndexOptions {
            interval: DEFAULT_INTERVAL,
            inline_budget: DEFAULT_INLINE_BUDGET,
            hint_spacing: DEFAULT_HINT_SPACING,
            max_hints: DEFAULT_MAX_HINTS,
        }
    }
}

impl IndexOptions {
    /// The defaults: `K` = [`DEFAULT_INTERVAL`], [`DEFAULT_INLINE_BUDGET`].
    pub fn new() -> Self {
        Self::default()
    }

    /// These options with checkpoint interval `interval`.
    pub fn with_interval(self, interval: u32) -> Self {
        IndexOptions { interval, ..self }
    }

    /// These options with inline budget `bytes`.
    pub fn with_inline_budget(self, bytes: usize) -> Self {
        IndexOptions { inline_budget: bytes, ..self }
    }

    /// These options with seek hints `spacing` frames apart (0 for none), at most `max`.
    pub fn with_hints(self, spacing: u32, max: usize) -> Self {
        IndexOptions { hint_spacing: spacing, max_hints: max, ..self }
    }
}

/// Default [`IndexOptions::hint_spacing`], in frames (about 0.1 s, 16 sectors of DST).
pub const DEFAULT_HINT_SPACING: u32 = 8;

/// Default [`IndexOptions::max_hints`]: 16 KiB.
pub const DEFAULT_MAX_HINTS: usize = 2048;

/// Most seek hints an index keeps or loads.
pub const MAX_HINTS: usize = 65_536;

/// A seek hint is used for a range whose first frame lies at most this many frames after
/// the hint's.
///
/// Not part of the public API: a tuning value of the seek index, not covered by semantic
/// versioning. It may change or go in any release.
#[doc(hidden)]
pub const HINT_REACH: u32 = 64;

/// Where a cursor made from an index started its scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResumedFrom {
    /// At the area's first audio sector, as a cursor made without an index.
    Start,
    /// At the checkpoint at sector `lsn`, after replaying the sectors from `replay_from`
    /// (equal to `lsn` when nothing was replayed) to rebuild the frame under assembly.
    #[non_exhaustive]
    Checkpoint {
        /// The checkpoint's LSN.
        lsn: u64,
        /// The first sector read.
        replay_from: u64,
    },
    /// Nowhere: the index is complete and no frame at or after the range's first is
    /// accepted, so every position is missing and nothing is read.
    End,
    /// At the area's first audio sector, after finding that the index does not hold
    /// sector `lsn` as the image has it (its digest differs): a stale index, or one of
    /// another image of the same size. The index was not used; the cursor records nothing.
    #[non_exhaustive]
    Discarded {
        /// The checkpoint whose sector differs.
        lsn: u64,
    },
    /// At sector `lsn`, provisionally (specification 4, 4.2 item 8, sacd-spec `82eac6c`):
    /// with no frame under assembly and the range's first frame as the next acceptable
    /// frame number, after `probes` reads that chose `lsn` (see [`SeekPolicy`]). The
    /// positions are provisional ([`Speculation`]). Both are 0 until the cursor first
    /// reads, which is when it chooses.
    #[non_exhaustive]
    Speculative {
        /// The sector the provisional reading began at, `L`.
        lsn: u64,
        /// The reads made to choose it.
        probes: u32,
    },
}

/// How cursors start a range that the seek index (if any) cannot reach cheaply.
///
/// [`SeekPolicy::Exact`], the default, starts every range from the area's first sector or
/// from a checkpoint of the seek index (specification 4, 4.2 items 6 and 7), so that its
/// positions are always this specification's. [`SeekPolicy::Speculative`] lets a cursor
/// begin far into an area without reading the sectors before it: **provisional reading**,
/// specification 4, 4.2 item 8 (sacd-spec `82eac6c`). Opting in is the caller's request
/// that item requires.
///
/// # Provisional reading
///
/// A cursor that would have to read more than [`SpeculativeOptions::min_gap_sectors`]
/// sectors before the range's estimated position chooses a sector `L` instead: it searches
/// the frame records' timecodes for a sector whose first frame record is numbered below the
/// range's first frame `u`, close before frame `u` (interpolation between the area's
/// track starts; then from the last probe at its density, the first time corrected toward
/// the average back to the other track start; then, once probes lie on both sides, regula
/// falsi with the Illinois weighting; with a bisection safeguard: a few reads of
/// [`SpeculativeOptions::probe_sectors`], and one larger read when an interval just
/// past or around frame `u` fits what is left of about 144 KiB; a fifth read, if the search
/// gets that far, reads what is left of 160 KiB around its guess, so that it can hold frame
/// `u` too, and the search goes on only if it finds no sector before frame `u`; at most a constant times
/// `log2(n + 1)` sectors for an area of `n` audio sectors, as 7.1 item 3 allows), and
/// begins at that sector, with no frame under assembly and `u` as the next acceptable frame
/// number. It reads on from its last probe, through frame `u` and on toward the range's
/// estimated end as far as those 144 KiB allow, in one call sized to that (less than 32
/// sectors too), and then on to the range's estimated end in calls of at
/// most [`MAX_READ_SECTORS`]: the range the caller asks for sizes the reads.
///
/// Its positions are exactly the specification's when both (4.2 item 8):
/// - (a) `a_L <= u`: no frame numbered `u` or more was accepted before `L` by a reader
///   processing from the first sector; and
/// - (b) the frame under assembly at `L` is none or has a frame number below `u`.
///
/// They hold on every image whose frames start in increasing frame number order (any
/// well-formed disc, repeated frame numbers included: the frames that start before `L` are
/// numbered at most `L`'s first record, which is below `u`; 4.3.3 and 4.4.3 item 3.3), but no read of `L` or later sectors can establish
/// them: one earlier sector can break (a). So the positions are **provisional** ([`Speculation::Pending`])
/// until a pass from the first sector establishes or refutes them. When (a) or (b) fails,
/// positions numbered `a*` or more are still exact, where `a*` is the next acceptable frame
/// number of a reader processing from the first sector just after it delivered or
/// discarded the frame under assembly at `L`; below `a*`, a provisional position can differ
/// whether or not the specification's is missing (a frame accepted before `L` is never
/// seen, and frames the specification discards can be accepted). Every frame a provisional
/// reading returns is a complete frame of the image, in increasing frame number order.
///
/// The malformed sectors and warnings of a provisional reading cover the sectors it
/// processes from `L` only (4.4.5 item 5); [`crate::TrackCursor::claim_lsn`] says so.
/// Its missing and invalid counts are provisional too (4.7.1 item 6).
///
/// # Not serving positions that will be refuted
///
/// No test of the sectors a provisional reading reads can tell that it will be refuted (4.2
/// item 8). A caller that must not serve positions that may differ can:
/// - wait for [`Speculation::Confirmed`] before serving: with a seek index kept,
///   [`crate::Disc::verify_speculation`] (on a clone, in another thread) settles a reading
///   once its pass reaches `L`, which costs that pass;
/// - serve at once, and on [`Speculation::Refuted`] (an event of
///   [`crate::Disc::take_seek_events`]) invalidate and re-read positions `first` to
///   `exact_from - 1`: the library cannot take back what it returned;
/// - read exactly ([`SeekPolicy::Exact`]) in an area whose TOC is implausible, for example
///   one whose audio sectors run past the image's end or over the other area's TOC or audio
///   sectors: a provisional reading there can land in sectors that are not this area's
///   audio, as on the corpus image `area-audio-past-end`, and is then refuted;
/// - use the **suspect** mark (4.2 item 8, sacd-spec `eafaaba`): a cursor's
///   [`crate::TrackCursor::suspect`] gives a reason of the library's own to doubt its reading
///   ([`Suspect`]: such a layout, or frame numbers that decreased between the sectors its
///   search read), and [`SpeculativeOptions::exact_when_suspect`] reads those exactly
///   instead. The mark is informative: it does not change how the reading is settled, and
///   a reading without it can still be refuted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SeekPolicy {
    /// Exact reads only: the default.
    #[default]
    Exact,
    /// Provisional reading where an exact start would read far.
    Speculative(SpeculativeOptions),
}

/// Options of [`SeekPolicy::Speculative`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpeculativeOptions {
    /// Read exactly when the exact start lies at most this many sectors before the range's
    /// estimated position (in proportion to the play time). Default 2 048 (4 MiB).
    pub min_gap_sectors: u64,
    /// Sectors per probe read while searching, 1 to 32. Default 8 (16 KiB).
    pub probe_sectors: u32,
    /// Most probes per search. Default 48; at most `2 x ceil(log2(n + 1)) + 4` are made in
    /// any case, for an area of `n` audio sectors.
    pub max_probes: u32,
    /// Read exactly, instead of provisionally, where a reading would be [`Suspect`]: in an
    /// area whose layout is suspect, and after a search that saw frame numbers decrease
    /// (4.2 item 8 allows either). Default `false`.
    pub exact_when_suspect: bool,
    /// The area's layout is suspect ([`Suspect::AreaLayout`]): set by a disc from its TOC for
    /// the cursors it makes, not by callers.
    pub(crate) layout_suspect: bool,
}

impl Default for SpeculativeOptions {
    fn default() -> Self {
        SpeculativeOptions {
            min_gap_sectors: 2048,
            probe_sectors: 8,
            max_probes: 48,
            exact_when_suspect: false,
            layout_suspect: false,
        }
    }
}

impl SpeculativeOptions {
    /// The defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// These options with `min_gap_sectors`.
    pub fn with_min_gap_sectors(self, sectors: u64) -> Self {
        SpeculativeOptions { min_gap_sectors: sectors, ..self }
    }

    /// These options with `probe_sectors` (clamped to 1 to 32 when used).
    pub fn with_probe_sectors(self, sectors: u32) -> Self {
        SpeculativeOptions { probe_sectors: sectors, ..self }
    }

    /// These options with `max_probes`.
    pub fn with_max_probes(self, probes: u32) -> Self {
        SpeculativeOptions { max_probes: probes, ..self }
    }

    /// These options with `exact_when_suspect`.
    pub fn with_exact_when_suspect(self, exact: bool) -> Self {
        SpeculativeOptions { exact_when_suspect: exact, ..self }
    }
}

/// Whether a cursor's positions are this specification's, or provisional (specification
/// 4, 4.2 item 8; see [`SeekPolicy`]).
///
/// A cursor chooses its start on its first read: check this after the first frame.
/// Before it, a cursor allowed to read provisionally shows `Pending { lsn: 0, .. }`, even
/// one that then finds an exact start better and reports [`Speculation::Exact`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Speculation {
    /// Not a provisional reading: the positions are exact.
    Exact,
    /// A provisional reading from sector `lsn` for positions `first` or more, not yet
    /// established or refuted (`lsn` is 0 until the cursor first reads).
    #[non_exhaustive]
    Pending {
        /// `L`.
        lsn: u64,
        /// `u`, the range's first frame when the reading began.
        first: u32,
    },
    /// A provisional reading whose conditions (a) and (b) a pass from the first sector has
    /// established: its positions are this specification's (4.2 item 8).
    #[non_exhaustive]
    Confirmed {
        /// `L`.
        lsn: u64,
        /// `u`.
        first: u32,
    },
    /// A provisional reading whose condition (a) or (b) fails: its positions numbered
    /// `first` to `exact_from - 1` are **possibly different** from this specification's
    /// (4.2 item 8), whether or not they are missing; from `exact_from` on they are exact.
    /// `exact_from` is at least the specification's `a*` (the next acceptable frame number
    /// of a reader from the first sector just after it delivered or discarded the frame
    /// under assembly at `L`): the larger of `a_L` and one more than that frame's number.
    #[non_exhaustive]
    Refuted {
        /// `L`.
        lsn: u64,
        /// `u`.
        first: u32,
        /// The last position the cursor had returned, if any.
        last_returned: Option<u32>,
        /// Positions from here on are exact.
        exact_from: u32,
    },
    /// A provisional reading that will not be checked: dropped past the limit of
    /// pending readings per index, or found to be of an index that does not
    /// match the image. Its positions stay provisional.
    #[non_exhaustive]
    Unverified {
        /// `L`.
        lsn: u64,
        /// `u`.
        first: u32,
    },
}

/// Why a provisional reading is **suspect**: a reason of the reader's own to expect its
/// conditions (a) or (b) to fail (specification 4, 4.2 item 8, sacd-spec `eafaaba`). The
/// mark is informative: a suspect reading is provisional like any other and is settled
/// exactly as any other ([`Speculation`]); a caller may choose not to serve its positions
/// before it is confirmed, or to read such areas exactly
/// ([`SpeculativeOptions::exact_when_suspect`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Suspect {
    /// The area's TOC places its audio sectors past the end of the image, or over the other
    /// area's TOC or audio sectors (checked by a disc from its TOC; a cursor made without a
    /// disc checks only the end of the image).
    AreaLayout,
    /// The first frame records of the sectors read while choosing `L` decrease from one
    /// sector to a later one.
    FrameNumbersDecrease,
}

/// Most provisional readings an index keeps waiting to be checked; past it, the oldest is
/// dropped as [`Speculation::Unverified`].
///
/// Not part of the public API: a tuning value of the seek index, not covered by semantic
/// versioning. It may change or go in any release.
#[doc(hidden)]
pub const MAX_CLAIMS: usize = 256;

/// Most verdicts kept waiting to be taken, per index ([`AreaIndex::take_events`]) and per
/// disc and area ([`crate::Disc::take_seek_events`]); past it, the oldest are dropped (the
/// cursors still hold their verdicts).
///
/// Not part of the public API: a tuning value of the seek index, not covered by semantic
/// versioning. It may change or go in any release.
#[doc(hidden)]
pub const MAX_EVENTS: usize = 4 * MAX_CLAIMS;

/// Appends `events` to `queue`, keeping the last [`MAX_EVENTS`].
pub(crate) fn queue_events(queue: &mut Vec<SeekEvent>, events: impl IntoIterator<Item = SeekEvent>) {
    queue.extend(events);
    if queue.len() > MAX_EVENTS {
        queue.drain(..queue.len() - MAX_EVENTS);
    }
}

/// What became of a provisional reading: an event of [`AreaIndex::take_events`] and
/// [`crate::Disc::take_seek_events`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SeekEvent {
    /// The area.
    pub slot: crate::Slot,
    /// The provisional reading, as the cursors that made it number it
    /// ([`crate::TrackCursor::claim`]).
    pub claim: u64,
    /// Its verdict: [`Speculation::Confirmed`], [`Speculation::Refuted`] or
    /// [`Speculation::Unverified`].
    pub speculation: Speculation,
}

static NEXT_CLAIM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The verdict on a provisional reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Confirmed,
    Refuted { exact_from: u32 },
    Unverified,
}

/// A provisional reading (`L`, `u`), shared by the cursor that made it (and its
/// continuations) and the index that checks it.
#[derive(Debug)]
pub(crate) struct Claim {
    pub(crate) id: u64,
    slot: crate::Slot,
    first: u32,
    lsn: std::sync::atomic::AtomicU64,
    /// One more than the last position returned, 0 for none.
    returned: std::sync::atomic::AtomicU32,
    verdict: std::sync::Mutex<Option<Verdict>>,
    /// The image the reading read ([`Image::id`]), 0 until it reads: it is checked
    /// against that image only.
    image: std::sync::atomic::AtomicU64,
}

impl Claim {
    pub(crate) fn new(slot: crate::Slot, first: u32) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Claim {
            id: NEXT_CLAIM.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            slot,
            first,
            lsn: std::sync::atomic::AtomicU64::new(0),
            returned: std::sync::atomic::AtomicU32::new(0),
            verdict: std::sync::Mutex::new(None),
            image: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Notes the image the reading reads.
    pub(crate) fn set_image(&self, id: u64) {
        self.image.store(id, std::sync::atomic::Ordering::Relaxed);
    }

    /// The image the reading read, if it has read.
    fn image(&self) -> Option<u64> {
        Some(self.image.load(std::sync::atomic::Ordering::Relaxed)).filter(|&id| id != 0)
    }

    pub(crate) fn set_lsn(&self, lsn: u64) {
        self.lsn.store(lsn, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn lsn(&self) -> u64 {
        self.lsn.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Notes that position `t` was returned.
    #[inline]
    pub(crate) fn returned(&self, t: u32) {
        self.returned.fetch_max(t.saturating_add(1), std::sync::atomic::Ordering::Relaxed);
    }

    fn verdict(&self) -> Option<Verdict> {
        // Nothing panics while the lock is held.
        *self.verdict.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Settles the claim as confirmed from saved established state (4.2 item 9).
    pub(crate) fn confirm_saved(&self) {
        self.settle(Verdict::Confirmed);
    }

    /// Settles the claim, once: whether this call did.
    fn settle(&self, verdict: Verdict) -> bool {
        let mut v = self.verdict.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if v.is_some() {
            return false;
        }
        *v = Some(verdict);
        true
    }

    pub(crate) fn speculation(&self) -> Speculation {
        let (lsn, first) = (self.lsn(), self.first);
        match self.verdict() {
            None => Speculation::Pending { lsn, first },
            Some(Verdict::Confirmed) => Speculation::Confirmed { lsn, first },
            Some(Verdict::Refuted { exact_from }) => {
                let r = self.returned.load(std::sync::atomic::Ordering::Relaxed);
                Speculation::Refuted { lsn, first, last_returned: r.checked_sub(1), exact_from }
            }
            Some(Verdict::Unverified) => Speculation::Unverified { lsn, first },
        }
    }

    fn event(&self) -> SeekEvent {
        SeekEvent { slot: self.slot, claim: self.id, speculation: self.speculation() }
    }
}

/// The state of a provisional reading at a checkpoint boundary it crossed, after it had
/// resynchronised (delivered a frame): where its frame under assembly started (`back`, as
/// in [`Checkpoint`], at most [`REPLAY_SECTORS`]), the digest of the sector, and one more
/// than the largest frame number it had delivered complete (`seen`). Used only by later
/// provisional starts (never by exact ones), and not saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Provisional {
    pub(crate) back: u32,
    pub(crate) digest: u64,
    pub(crate) seen: u32,
    /// The number of the frame under assembly there, if any.
    pub(crate) under: Option<u32>,
}

/// The provisional checkpoints a provisional reading records.
#[derive(Debug)]
pub(crate) struct ProvisionalRecorder {
    interval: u64,
    next: u64,
    pub(crate) list: Vec<(u64, Provisional)>,
}

impl ProvisionalRecorder {
    /// A recorder of the boundaries `start + j x interval` after `from`.
    pub(crate) fn new(start: u64, from: u64, interval: u32) -> Box<Self> {
        let k = u64::from(interval.max(1));
        let next = start + (from - start) / k * k + k;
        Box::new(ProvisionalRecorder { interval: k, next, list: Vec::new() })
    }

    /// The interval the boundaries are numbered by.
    pub(crate) fn interval(&self) -> u64 {
        self.interval
    }

    #[inline]
    pub(crate) fn due(&self, lsn: u64) -> bool {
        lsn == self.next
    }

    /// Records nothing more: the reading met an unreadable sector (#435). What it recorded
    /// before stays.
    pub(crate) fn halt(&mut self) {
        self.next = u64::MAX;
    }

    /// Records the boundary before sector `lsn`, if the reading has resynchronised.
    pub(crate) fn record(
        &mut self,
        lsn: u64,
        under: Option<(u64, u32)>,
        seen: u32,
        sector: &[u8; SECTOR_SIZE],
    ) {
        self.next += self.interval;
        let back = under.map_or(0, |(b, _)| b);
        if seen > 0 && back <= REPLAY_SECTORS {
            // At most REPLAY_SECTORS.
            let back = back as u32;
            let under = under.map(|(_, n)| n);
            self.list.push((lsn, Provisional { back, digest: digest(sector), seen, under }));
        }
    }
}

/// The seek hints a cursor records as it reads: sectors whose first frame record is at
/// least the spacing after the last one recorded (or below it).
#[derive(Clone, Debug)]
pub(crate) struct HintRecorder {
    spacing: u32,
    last: Option<u32>,
    pub(crate) list: Vec<(u32, u32)>,
    /// The last sector with a frame record seen and not recorded: recorded when the reading
    /// ends, so that the hints reach the end of what was read.
    tail: Option<(u32, u32)>,
    /// The reading has ended: whatever is recorded is news.
    flushed: bool,
}

/// Seek hints a cursor holds before an index takes them.
const HINTS_PER_TAKE: usize = 64;

impl HintRecorder {
    /// Notes sector `lsn`, whose bytes are `sector`.
    #[inline]
    pub(crate) fn see(&mut self, lsn: u64, sector: &[u8; SECTOR_SIZE]) {
        let Some(t) = first_record(sector) else { return };
        // Audio LSNs come from u32 fields.
        let Ok(lsn) = u32::try_from(lsn) else { return };
        if self.last.is_none_or(|l| t >= l.saturating_add(self.spacing) || t < l)
            && self.list.len() < MAX_HINTS
        {
            self.list.push((lsn, t));
            self.last = Some(t);
            self.tail = None;
        } else {
            self.tail = Some((lsn, t));
        }
    }

    /// The reading has ended: records the last sector seen, and makes the hints news.
    pub(crate) fn flush(&mut self) {
        if let Some(tail) = self.tail.take() {
            if self.list.len() < MAX_HINTS {
                self.list.push(tail);
            }
        }
        self.flushed = true;
    }

    /// The hints recorded, taken.
    pub(crate) fn take(&mut self) -> Vec<(u32, u32)> {
        self.flushed = false;
        std::mem::take(&mut self.list)
    }

    /// Whether enough hints wait for an index to take them, or the reading has ended.
    #[inline]
    pub(crate) fn has_news(&self) -> bool {
        self.list.len() >= HINTS_PER_TAKE || (self.flushed && !self.list.is_empty())
    }
}

/// A seek hint to begin at: (sector, its first record's frame number, the end of the read
/// to make there, and the digest the sector must have when a saved confirmation covers the
/// range).
pub(crate) type Hint = (u64, u32, u64, Option<u64>);

/// A provisional start still to be chosen: on the cursor's first read, from the area's
/// play time and the exact plan the cursor holds meanwhile.
#[derive(Debug)]
pub(crate) struct Speculate {
    pub(crate) first: u32,
    /// The range's end, to size the first read.
    pub(crate) end: u32,
    pub(crate) playtime: u32,
    pub(crate) interval: u32,
    pub(crate) options: SpeculativeOptions,
    /// The area's track starts (LSN, frame number), to steer the search.
    pub(crate) knots: Vec<(u64, u32)>,
    /// The exact start, used when the search finds nothing better.
    pub(crate) exact: Box<AreaCursor>,
    /// Where the exact start begins: the search looks past it.
    pub(crate) from: u64,
    /// A seek hint to begin at instead of searching: (sector, its first record's frame
    /// number, the end of the read to make there, and the digest the sector must have when
    /// a saved confirmation covers the range).
    pub(crate) hint: Option<Hint>,
    /// The start LSN of a track that begins at `first`, past the hint's sector and before
    /// the end of its read: begun at instead of the hint when its first record is at most
    /// `first` (issue #431).
    pub(crate) track_start: Option<u64>,
}

/// The first frame record of a sector, as a frame number (specification 4, 4.3.2).
pub(crate) fn first_record(sector: &[u8]) -> Option<u32> {
    let header = *sector.first()?;
    let (f, k) = ((header >> 2) & 7, usize::from(header >> 5));
    if f == 0 {
        return None;
    }
    let r = 1 + 2 * k;
    let tc = sector.get(r..r + 3)?;
    Some((u32::from(tc[0]) * 60 + u32::from(tc[1])) * 75 + u32::from(tc[2]))
}

/// Most sectors one probe reads before giving up on finding a frame record (a DST frame
/// spans at most 31 sectors on well-formed discs, 4.3.3).
const PROBE_SPAN: u64 = 32;

/// The search stops once the sector found is estimated to lie at most this many sectors
/// before the frame wanted: reading them costs less than another probe.
///
/// Regula falsi aims this many sectors (and half a probe) early, so that a guess that is a
/// little off tends to land just before the frame wanted, which a read from there covers.
const ILLINOIS_MARGIN: u64 = 4;
const CLOSE_SECTORS: u64 = 16;

/// The most sectors the search and the read through the range's first frame are meant to
/// take together (144 KiB): the search reads all of a narrow enough interval at once within
/// it, and the read after a provisional start goes through the range's first frame and on
/// toward the range's estimated end only as far as it allows (if the first frame is further
/// than the budget reaches, the reads after it, toward the range's end, get it).
pub(crate) const FIRST_FRAME_BUDGET: u64 = 72;

/// The read calls a cold seek is meant to take through the range's first frame (issue #123):
/// the read that would be the last of them reads all of [`LAST_READ_BUDGET`] that is left, so
/// that it can end the search and hold the first frame at once.
const SEARCH_CALLS: u32 = 5;

/// The most sectors the search may take when its last read under [`SEARCH_CALLS`] reads all
/// that is left (160 KiB): a little more than [`FIRST_FRAME_BUDGET`], which the other reads
/// keep to.
const LAST_READ_BUDGET: u64 = 80;

/// Most sectors a cursor reads in one call (1 MiB): after a provisional start, a cursor reads
/// up to the range's estimated end in calls of up to this many sectors, and after a resume
/// from a seek index its first read is sized to the range (at most the replay, the interval
/// and 64 sectors); every other read is at most 32 sectors. A sized read trades bytes for
/// round trips: a range of a frame or two after a resume reads up to `W + K + 64` sectors in
/// one call where 32-sector reads would have stopped earlier in two or three, and a failing
/// device fails that one read before frames the smaller reads would have returned. A cancellation request ([`crate::CancelToken`]) that arrives during
/// such a read takes effect once it completes.
pub const MAX_READ_SECTORS: u64 = 512;

/// A read of a search: its first sector, its bytes and its unreadable runs.
pub(crate) type Chunk = (u64, Vec<u8>, Vec<(u64, u64)>);

/// What [`locate`] found.
#[derive(Debug)]
pub(crate) struct Located {
    /// The sector found (the search interval's start if none): its first frame record is
    /// numbered below the frame wanted.
    pub(crate) lsn: u64,
    /// The reads made.
    pub(crate) reads: u32,
    /// The last read that holds `lsn`, as (first sector, bytes, unreadable runs as in
    /// [`Image::read_audio`]), to read on from.
    pub(crate) chunk: Option<Chunk>,
    /// The frame number of `lsn`'s first record (0 if none was found).
    pub(crate) frame: u32,
    /// Sectors per frame around `lsn`, as (sectors, frames), frames at least 1.
    pub(crate) density: (u64, u32),
    /// Whether the first frame records the probes read decrease from one sector to a later
    /// one (a reason to mark the reading suspect, 4.2 item 8).
    pub(crate) decreasing: bool,
    /// The sectors the probes read.
    pub(crate) used: u64,
}

/// The point to interpolate the frame `first` between, within `[lo, hi)`: the tightest of the
/// bounds and the knots (track starts) inside it, which steer the guess but never narrow the
/// interval (a hostile TOC costs probes, not correctness).
fn bracket(lo: (u64, u32), hi: (u64, u32), knots: &[(u64, u32)], first: u32) -> ((u64, u32), (u64, u32)) {
    let inside = |&&(l, t): &&(u64, u32)| l > lo.0 && l < hi.0 && t >= lo.1 && t <= hi.1;
    // The nearest frame numbers on each side, then the nearest sectors.
    let a = knots
        .iter()
        .filter(inside)
        .filter(|k| k.1 <= first)
        .max_by_key(|k| (k.1, k.0))
        .copied()
        .unwrap_or(lo);
    let b = knots
        .iter()
        .filter(inside)
        .filter(|k| k.1 > first && k.0 > a.0)
        .min_by_key(|k| (k.1, k.0))
        .copied()
        .unwrap_or(hi);
    if b.1 > a.1 { (a, b) } else { (lo, hi) }
}

/// Searches `[lo, hi)` for a sector whose first frame record's timecode is below
/// `first`, as close before the frame numbered `first` as the probes allow (see
/// [`Located`]). `knots` are (LSN, frame number) points to interpolate between, such as
/// the track starts. `on_read` is told the sectors of each read; a cancellation request
/// ([`crate::CancelToken`]) is honoured before each.
pub(crate) fn locate<R: Read + Seek>(
    image: &mut Image<R>,
    (mut lo, mut hi): (u64, u64),
    (first, playtime): (u32, u32),
    knots: &[(u64, u32)],
    options: &SpeculativeOptions,
    on_read: &mut dyn FnMut(u64),
) -> Result<Located, Error> {
    let per = u64::from(options.probe_sectors.clamp(1, 32));
    // Specification 7, 7.1 item 3: at most a constant times log2(n + 1) sectors.
    let n = hi.saturating_sub(lo);
    let log = u64::BITS - n.leading_zeros();
    let max = options.max_probes.min(2 * log + 4);
    // A read that ends the search may read past `hi`, up to the interval's end.
    let end = hi;
    let mut buf = vec![0u8; per.max(LAST_READ_BUDGET) as usize * SECTOR_SIZE];
    let (mut lo_t, mut hi_t) = (0u32, playtime.max(first.saturating_add(1)));
    // Whether `hi` comes from a probe (not from the interval's end), and the Illinois halvings
    // of each bound's weight in regula falsi, with the bound the last step moved.
    let mut hi_probed = false;
    let (mut halved_lo, mut halved_hi, mut moved) = (0u32, 0u32, None::<bool>);
    let (mut reads, mut halve, mut found_lo, mut slow) = (0u32, false, false, 0u32);
    let mut chunk: Option<Chunk> = None;
    let mut bad = Vec::new();
    // The records the last two probes found nearest `first` (sector, frame number), and the
    // last probe's own sectors per frame (sectors, frames): on a disc of uneven bit rate
    // they predict the frame's sector better than an average over a long interval.
    let (mut anchor, mut previous) = (None::<(u64, u32)>, None::<(u64, u32)>);
    let mut local: Option<(u64, u32)> = None;
    // The area's average sectors per frame.
    let average = (n, playtime.max(1));
    // Sectors per frame near the anchor: between the last two anchors when they are at
    // least 3 frames apart, else the last probe's when it saw 2 records or more, else the
    // area's average.
    let density = |anchor: Option<(u64, u32)>, previous: Option<(u64, u32)>, local: Option<(u64, u32)>| {
        let secant = anchor.zip(previous).and_then(|((m, t), (pm, pt))| {
            let (s, f) = (m.abs_diff(pm), t.abs_diff(pt));
            (f >= 3 && (m > pm) == (t > pt)).then_some((s, f))
        });
        secant.or(local).unwrap_or(average)
    };
    let sectors = |(s, f): (u64, u32), frames: u32| {
        u64::try_from(u128::from(frames) * u128::from(s) / u128::from(f.max(1))).unwrap_or(u64::MAX)
    };
    // Every (sector, first record) the probes read, to see whether they decrease.
    let mut records: Vec<(u64, u32)> = Vec::new();
    let mut used = 0u64;
    // The probes aim at the start of the frame before `first`, whose record must be found
    // below `first`.
    let want = first.saturating_sub(1);
    while hi - lo > PROBE_SPAN && reads < max {
        let mut d = density(anchor, previous, local);
        if found_lo && sectors(d, first - lo_t) <= CLOSE_SECTORS {
            break;
        }
        let ((a, a_t), (b, b_t)) = bracket((lo, lo_t), (hi, hi_t), knots, first);
        // The first correction after the first probe: the geometric mean of that probe's own
        // density and the average back to the knot on the other side of `first`. Where the
        // density changes along the way (a loud passage after a quiet one), the first is too
        // high and the second too low.
        if previous.is_none() {
            if let (Some((m, t)), Some((ls, lf))) = (anchor, local) {
                let (om, ot) = if t > first { (a, a_t) } else { (b, b_t) };
                if ot != t && om != m {
                    let avg = m.abs_diff(om) as f64 / f64::from(t.abs_diff(ot));
                    let mean = (avg * ls as f64 / f64::from(lf)).sqrt();
                    d = ((mean * 1024.0) as u64, 1024);
                }
            }
        }
        let guess = if found_lo && hi_probed {
            // Regula falsi between the two probed bounds, the Illinois way: a bound kept by
            // two steps in a row has its weight halved, so that the guesses do not creep up
            // on `first` from one side. Half a probe and a few sectors early.
            let fl = u128::from(want - lo_t) << (32 - halved_lo.min(32));
            let fh = u128::from(hi_t.saturating_sub(want)) << (32 - halved_hi.min(32));
            let x = lo + (u128::from(hi - lo) * fl / (fl + fh).max(1)) as u64;
            x.saturating_sub(per / 2 + ILLINOIS_MARGIN)
        } else if halve {
            a + (b - a) / 2
        } else if let Some((m, t)) = anchor {
            // From the last probe's record at the local density, half a probe early.
            let dist = sectors(d, want.abs_diff(t));
            if want >= t { m.saturating_add(dist) } else { m.saturating_sub(dist) }.saturating_sub(per / 2)
        } else {
            let num = u128::from(first.saturating_sub(a_t));
            let den = u128::from(b_t.saturating_sub(a_t).max(1));
            // Half a probe before the estimate, so that the probe tends to straddle it.
            (a + (u128::from(b - a) * num / den) as u64).saturating_sub(per / 2)
        }
        .clamp(lo + 1, hi - 1);
        // The frames between `first` and the nearest bound, which each step must halve.
        let gap = |a_t: u32, b_t: u32| first.saturating_sub(a_t).min(b_t.saturating_sub(first));
        let before = gap(a_t, b_t);
        // One probe: from `guess`, `per` sectors at a time, until a record, starting reads
        // only below `guess + PROBE_SPAN` (the last may end up to `per - 1` past it) and
        // below `hi`, so a record found lies in `[guess, hi)`. Every record of the read
        // counts: the last sector whose first record is below `first`, and the first after
        // it whose first record is not.
        let (mut below, mut above, mut any) = (None, false, None);
        let mut last: Option<(u64, u32)> = None;
        let (mut guess, mut size, mut final_read) = (guess, per, false);
        let left = FIRST_FRAME_BUDGET.saturating_sub(used);
        if hi_probed {
            // Frame `first` starts a few frames before `hi`: read back from there, through
            // `hi`, at the highest density seen, if that fits what is left of the budget.
            let dense = [d, average, local.unwrap_or(average)]
                .into_iter()
                .max_by(|x, y| (u128::from(x.0) * u128::from(y.1)).cmp(&(u128::from(y.0) * u128::from(x.1))))
                .unwrap_or(average);
            let back = sectors(dense, hi_t.saturating_sub(first) + 1);
            let start = hi.saturating_sub(back + back / 8 + 4).max(if found_lo { lo } else { 0 });
            if hi + 1 - start <= left {
                (guess, size, final_read) = (start, hi + 1 - start, true);
            } else if found_lo && hi - lo <= left && left > per {
                // The whole interval at once: frame `first` starts in it.
                (guess, size, final_read) = (lo, hi - lo, true);
            }
        }
        // The last read under `SEARCH_CALLS` reads what is left of `LAST_READ_BUDGET`, so that
        // it holds frame `first` too: on from where a final read starts; otherwise around the
        // guess, more of it before than after (the guesses of regula falsi fall on the same
        // side where the bit rate changes, and frame `first` takes some sectors after its
        // start). If it finds no sector below `first`, the search goes on.
        let rest = LAST_READ_BUDGET.saturating_sub(used);
        if reads + 1 == SEARCH_CALLS && rest > size {
            if final_read {
                size = rest.min(hi.saturating_add(PROBE_SPAN) - guess).max(size);
            } else {
                guess = (guess + per / 2).saturating_sub(rest * 5 / 8).max(lo + 1);
                (size, final_read) = (rest, true);
            }
        }
        let mut at = guess;
        while any.is_none() && at < hi.min(guess + PROBE_SPAN.max(size)) && reads < max {
            // A final read is not cut at `hi`: the sectors after it hold the rest of frame
            // `first`, and the search ends with it.
            let count = size.min(if final_read { end } else { hi } - at);
            let read = &mut buf[..count as usize * SECTOR_SIZE];
            image.check_cancel()?;
            // Unreadable sectors come back as zeros, which hold no frame record.
            if image.read_audio(at, read, &mut bad)? == crate::image::ReadOutcome::OutOfRange {
                return Err(Error::InvalidArgument("audio sectors outside the image"));
            }
            on_read(count);
            reads += 1;
            used += count;
            for i in 0..count {
                let Some(t) = first_record(&read[i as usize * SECTOR_SIZE..]) else { continue };
                records.push((at + i, t));
                any = any.or(Some((at + i, t)));
                last = Some((at + i, t));
                if t < first {
                    (below, above) = (Some((at + i, t)), false);
                } else {
                    // A record at or past `first` after the last one below it: only
                    // whether there is one is read, not which. One seen before any record
                    // below it is never read: a later record below resets `above`, and
                    // without one it is read only where `below` is Some (#465).
                    above = true;
                }
            }
            if below.is_some() {
                chunk = Some((at, read.to_vec(), bad.clone()));
            }
            at += count;
        }
        if let (Some((m1, t1)), Some((m2, t2))) = (any, last) {
            previous = anchor;
            anchor = Some(below.unwrap_or((m1, t1)));
            local = (m2 > m1 && t2 > t1).then(|| (m2 - m1, t2 - t1));
        }
        let found_now = below.is_some();
        match (below, any.map(|(_, t)| t)) {
            (Some((m, t)), _) => {
                (lo, lo_t, found_lo) = (m, t, true);
                (halved_lo, halved_hi) = (0, if moved == Some(false) { halved_hi + 1 } else { 0 });
                moved = Some(false);
                if above {
                    // Frame `first` starts within this read: done.
                    break;
                }
            }
            (None, Some(t)) => {
                (hi, hi_t, hi_probed) = (guess, t.max(lo_t.saturating_add(1)), true);
                (halved_hi, halved_lo) = (0, if moved == Some(true) { halved_lo + 1 } else { 0 });
                moved = Some(true);
            }
            (None, None) => hi = guess,
        }
        // A final read that finds no sector below `first` ends the search only if it began
        // at or before `lo`, so that no sector is left to search before it (issue #434): it
        // started past frame `first`'s start, its records are a new upper bound, and the
        // search goes on below it, within the probes left.
        if final_read && (found_now || guess <= lo) {
            break;
        }
        // Two steps in a row that did not at least halve the frames between `first` and the
        // nearest bound are followed by a bisection (of the interval between the tightest
        // knots): the first such step gives the secant its second point.
        let ((_, a_t), (_, b_t)) = bracket((lo, lo_t), (hi, hi_t), knots, first);
        slow = if halve || gap(a_t, b_t).saturating_mul(2) <= before { 0 } else { slow + 1 };
        halve = slow >= 2;
    }
    // `chunk` holds `lo`: only a round that finds a record below `first` sets it, to the read
    // that holds that record, and the same round sets `lo` to it (and `found_lo`); a round that
    // finds none changes neither (#465).
    // For sizing the read that follows, the larger of the two: reading a few sectors too
    // many costs less than another call.
    let density = [density(anchor, previous, local), average]
        .into_iter()
        .max_by(|a, b| (u128::from(a.0) * u128::from(b.1)).cmp(&(u128::from(b.0) * u128::from(a.1))))
        .unwrap_or(average);
    records.sort_unstable_by_key(|r| r.0);
    let decreasing = records.windows(2).any(|w| w[1].1 < w[0].1);
    Ok(Located { lsn: lo, reads, chunk, frame: lo_t, density, decreasing, used })
}

/// The reading state of the scan at a boundary `c = S0 + jK`, before sector `c`
/// (specification 4, 4.4.1 and 4.5): `a`, the malformed sectors before `c`, and where the
/// frame under assembly started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Checkpoint {
    /// `a` at `c`.
    pub(crate) next_acceptable: u32,
    /// `c - r` for a frame under assembly that started in sector `r`, 0 for none.
    pub(crate) back: u32,
    /// Malformed sectors in `[S0, c)`.
    pub(crate) malformed_before: u64,
    /// FNV-1a of sector `c`, the first sector a resume reads after its replay.
    pub(crate) digest: u64,
}

/// The bytes of a frame under assembly that started in sector `start`: the longest prefix
/// any checkpoint holds. A frame under assembly only grows, so the checkpoints within one
/// frame share one buffer, and a frame spread over many checkpoints costs its bytes once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) start: u64,
    pub(crate) bytes: Vec<u8>,
}

/// The frame under assembly of the checkpoint numbered `at`: the first `len` bytes of
/// frame `frame`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) at: u32,
    pub(crate) frame: u32,
    pub(crate) len: u32,
    pub(crate) number: u32,
    pub(crate) kind: FrameKind,
    pub(crate) remaining: i32,
}

/// Stored frames under assembly, by increasing checkpoint number and start sector.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stored {
    pub(crate) frames: Vec<Frame>,
    pub(crate) held: Vec<Held>,
    /// Bytes of `frames`.
    pub(crate) used: usize,
}

impl Stored {
    /// Stores the frame under assembly of checkpoint `at` (after every one stored), which
    /// started in sector `start` and holds `data`, if its new bytes fit in `budget` bytes
    /// in all: whether it was stored. Bytes the last frame already holds cost nothing.
    pub(crate) fn add(
        &mut self,
        at: u32,
        start: u64,
        (number, kind, remaining): (u32, FrameKind, i32),
        data: &[u8],
        budget: usize,
    ) -> bool {
        if data.len() > MAX_FRAME_BYTES {
            return false;
        }
        let frames = self.frames.len();
        let frame = match self.frames.last_mut() {
            Some(f) if f.start == start => {
                let common = f.bytes.len().min(data.len());
                // Always a prefix of the same frame; anything else is not stored. So is one
                // shorter than the last held or of another number or kind (a loaded
                // index's, forged): loading requires the checkpoints of one buffer to hold
                // the same frame, never less of it (#461).
                let last = self.held.last().filter(|h| h.frame as usize + 1 == frames);
                if f.bytes[..common] != data[..common]
                    || last
                        .is_some_and(|h| (h.number, h.kind) != (number, kind) || data.len() < h.len as usize)
                {
                    return false;
                }
                let grow = data.len() - common;
                if self.used + grow > budget {
                    return false;
                }
                f.bytes.extend_from_slice(&data[common..]);
                self.used += grow;
                self.frames.len() - 1
            }
            _ => {
                if self.used + data.len() > budget {
                    return false;
                }
                self.frames.push(Frame { start, bytes: data.to_vec() });
                self.used += data.len();
                self.frames.len() - 1
            }
        };
        // At most MAX_FRAME_BYTES bytes, and fewer frames than checkpoints.
        let (frame, len) = (frame as u32, data.len() as u32);
        self.held.push(Held { at, frame, len, number, kind, remaining });
        true
    }

    /// The frame under assembly of checkpoint `at`, if stored.
    pub(crate) fn get(&self, at: u32) -> Option<(&Held, &[u8])> {
        let h = &self.held[self.held.binary_search_by_key(&at, |h| h.at).ok()?];
        Some((h, self.bytes(h)))
    }

    pub(crate) fn bytes(&self, h: &Held) -> &[u8] {
        self.frames.get(h.frame as usize).and_then(|f| f.bytes.get(..h.len as usize)).unwrap_or(&[])
    }

    fn memory(&self) -> usize {
        self.held.capacity() * std::mem::size_of::<Held>()
            + self.frames.capacity() * std::mem::size_of::<Frame>()
            + self.frames.iter().map(|f| f.bytes.capacity()).sum::<usize>()
    }

    /// Copies the frame under assembly of `other`'s checkpoint `at` (which started in
    /// sector `start`) as this one's, within `budget`.
    fn take(&mut self, other: &Stored, at: u32, start: u64, budget: usize) {
        if let Some((h, bytes)) = other.get(at) {
            self.add(at, start, (h.number, h.kind, h.remaining), bytes, budget);
        }
    }
}

/// The state once the scan has ended (specification 4, 4.4.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EndState {
    /// `a` after the last delivery.
    pub(crate) next_acceptable: u32,
    /// Malformed sectors of the area.
    pub(crate) malformed: u64,
}

/// How a cursor made from an index starts.
#[derive(Debug)]
pub(crate) enum Plan<'a> {
    /// At the area's first audio sector.
    Start,
    /// At a checkpoint.
    At {
        lsn: u64,
        checkpoint: Checkpoint,
        /// Its frame under assembly when stored, else replayed from `lsn - back`.
        held: Option<(&'a Held, &'a [u8])>,
    },
    /// After the end.
    End(EndState),
}

/// The frame under assembly at a boundary, as the cursor holds it.
pub(crate) struct Assembling<'a> {
    pub(crate) start_lsn: u64,
    pub(crate) number: u32,
    pub(crate) kind: FrameKind,
    pub(crate) remaining: i32,
    pub(crate) data: &'a [u8],
}

/// FNV-1a (64-bit) of a sector.
pub(crate) fn digest(sector: &[u8; SECTOR_SIZE]) -> u64 {
    sector.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

// Indexes are built on one thread and used on others.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<AreaIndex>();
};

/// Saved reading state of one area: the scan's state every [`IndexOptions::interval`]
/// sectors from the area's first audio sector up to the index's frontier, so that a cursor
/// can start a frame range there instead of at the first sector (see the [module
/// documentation](self)).
///
/// # One index per image
///
/// An index holds the reading state of one area of **one image**. Its key (the area's
/// slot, audio sector range and channel count, and the image's sector count) cannot tell
/// apart two images of the same size and layout, such as two rips of one disc, and an index
/// fed from both would mix their state: a later read of one could report the other's
/// malformed sectors and warnings, or frames under assembly, with no error. So within a
/// process, an index is of the image of the first cursor it takes checkpoints from
/// ([`AreaIndex::absorb`], [`AreaIndex::extend`]; [`crate::Image::id`], which the discs
/// made by [`crate::Disc::share`] and `clone` share), and refuses cursors and reads of any
/// other. A provisional reading it takes ([`SeekPolicy`]) binds it the same way, and the
/// reading is checked only against the image it read. That identity is not saved: an index loaded with [`AreaIndex::from_bytes`] (or
/// given to [`crate::Disc::set_seek_index`]) takes the image of its first absorb or
/// extend, and is trusted to be of it (loading is safe, not exact; see the [module
/// documentation](self#trust)).
///
/// # Memory
///
/// At most 24 bytes per `K` existing audio sectors (one checkpoint each), plus the
/// frames under assembly stored within [`IndexOptions::inline_budget`] (each at most
/// [`MAX_FRAME_BYTES`]), plus the LSNs of the first [`MAX_MALFORMED_WARNINGS`] malformed
/// sectors (16 KiB): [`AreaIndex::memory`] reports it. A 50-minute 2-channel DST area
/// (475 000 sectors) at `K = 64` takes about 180 KB. A damage record (see [Unreadable
/// sectors](self#unreadable-sectors)) adds at most 48 bytes per `K` existing audio sectors,
/// 16 bytes per run of unreadable sectors (at most 4096 runs) and its own malformed LSNs
/// (16 KiB).
///
/// # Seek hints
///
/// An index also keeps **seek hints** (the locator samples of specification 4, 4.2 item 8,
/// sacd-spec `cb9530b`): sectors whose first frame record its cursors read, with that
/// record's frame number, at least [`IndexOptions::hint_spacing`] frames apart, at most
/// [`IndexOptions::max_hints`] of them (8 bytes each). They are saved with the index, so
/// that after a remount a provisional reading ([`SeekPolicy::Speculative`]) of a range near
/// one read before needs no search: it begins at the hint with the largest frame number
/// below the range's first frame (if it is close enough below), and reads from
/// there through the next hint past the range in **one read call** (at most
/// [`MAX_READ_SECTORS`]). A hint only chooses `L`: the positions are provisional
/// ([`Speculation::Pending`]) as from any provisional start, whatever the hint says, unless
/// a saved confirmation covers them (below). The hint's sector is read anyway; if its first record is not the hint's, the
/// hints are of another image or a stale one: the cursor logs a warning, searches as
/// without hints, and the index drops them.
///
/// A disc that keeps the index ([`crate::Disc::enable_seek_index`],
/// [`crate::Disc::set_seek_index`]) also gives it a fingerprint of its TOC (the image's
/// sector count and format, the master TOC's version, album and disc catalogue numbers,
/// genres, area pointers, flags and date, and the area TOC's fields and track list; not
/// text), saved with it: a disc with another TOC refuses it, at no cost in reads.
///
/// # Saved confirmations
///
/// Saved confirmations are used and kept only by an index whose TOC fingerprint a disc of
/// this process has checked against its own TOC ([`crate::Disc::enable_seek_index`],
/// [`crate::Disc::set_seek_index`]; not saved): an index loaded with
/// [`AreaIndex::from_bytes`] and used directly ([`crate::CursorOptions::with_index`],
/// [`AreaIndex::extend`]) keeps its readings provisional and records
/// no confirmation, whatever image it reads.
///
/// When verification ([`AreaIndex::verify`]) confirms a provisional reading from `L` for
/// positions `u_L` or more, such an index keeps (`L`, `u_L`) and the
/// digest of sector `L`, and saves them (16 bytes each, at most
/// [`IndexOptions::max_hints`]). What that pass established, (a) and (b) of 4.2 item 8 at
/// `L`, holds for every later reading from `L` with `u >= u_L`, and stays established after
/// saving and loading for an image whose sectors before `L` are the bytes the pass read
/// (specification 4, 4.2 item 9, sacd-spec `cb9530b`). So a hinted reading from such an `L`
/// for `u >= u_L` is reported [`Speculation::Confirmed`] at once, without another pass,
/// when the index is bound to this disc (its key and TOC fingerprint, checked by
/// [`crate::Disc::set_seek_index`]) and sector `L`, read anyway, has the digest kept. That
/// sameness check is the index's trust model ([module documentation](self#trust)): it covers
/// the sectors before `L` by the disc's identity, not by reading them; an index saved for one
/// image and loaded for a re-rip of the same disc with the same TOC and a different sector
/// before `L` would be trusted. **Trust boundary:** saved confirmations, like saved exact
/// checkpoints, are trusted for any image whose TOC fingerprint and key match, so a re-rip
/// with different audio bytes would get confirmed readings that differ from its own; key
/// saved indexes by the image file's identity (path, size and modification time, or a
/// content hash) as well.
// Specification 7, 7.1 item 2 (sacd-spec `cb9530b`): saved locator samples, a constant
// number of bytes each, their number chosen by the caller and checked when loaded.
// Specification 7, 7.1 item 2 (sacd-spec `da6b900`): a constant number of bytes per
// existing audio sector, plus at most one 65 536-byte frame under assembly per saved state
// that holds one, their number chosen by the caller (the inline budget).
#[derive(Clone, Debug)]
pub struct AreaIndex {
    key: AreaKey,
    /// The area's existing audio sectors, `[start, end)`.
    start: u64,
    end: u64,
    interval: u32,
    inline_budget: usize,
    /// The checkpoints at `start + j x interval`, `j = 0, 1, ...`, without gaps.
    checkpoints: Vec<Checkpoint>,
    /// Stored frames under assembly.
    stored: Stored,
    end_state: Option<EndState>,
    /// The first [`MAX_MALFORMED_WARNINGS`] malformed sectors below the frontier.
    malformed: Vec<u32>,
    /// The image of the first cursor this index took checkpoints from ([`Image::id`],
    /// unique within the process; not saved), whose cursors alone it takes from then on.
    image_id: Option<u64>,
    /// Provisional readings waiting to be checked (not saved).
    claims: Vec<std::sync::Arc<Claim>>,
    /// Provisional checkpoints past the frontier, for provisional starts only (not saved).
    provisional: std::collections::BTreeMap<u64, Provisional>,
    /// Verdicts not yet taken.
    events: Vec<SeekEvent>,
    /// Seek hints: (sector, its first frame record's number), by increasing sector.
    samples: Vec<(u32, u32)>,
    hint_spacing: u32,
    max_hints: usize,
    /// The disc's TOC fingerprint ([`toc_fingerprint`]), once a disc kept the index.
    fingerprint: Option<u64>,
    /// Whether a disc of this process checked the fingerprint against its own TOC
    /// ([`AreaIndex::bind_fingerprint`]): only then are confirmations used or kept (4.2
    /// item 9). Not saved: a loaded index has it only once a disc has checked it.
    fingerprint_checked: bool,
    /// Established provisional starts (specification 4, 4.2 item 9): (`L`, `u_L`, digest of
    /// sector `L`), by increasing `L`, for an index with a fingerprint.
    confirmed: Vec<(u32, u32, u64)>,
    /// The state of a scan that met unreadable sectors, past the first of them (#441):
    /// shared with the cursors that may start from it until they first read (#443).
    damage: std::sync::Arc<damage::Damage>,
}

/// Two indexes are equal when they hold the same reading state: the image they were
/// built from in this process is not part of it.
impl PartialEq for AreaIndex {
    fn eq(&self, other: &Self) -> bool {
        (self.key, self.start, self.end, self.interval, self.inline_budget)
            == (other.key, other.start, other.end, other.interval, other.inline_budget)
            && self.checkpoints == other.checkpoints
            && self.stored == other.stored
            && self.end_state == other.end_state
            && self.malformed == other.malformed
            && self.damage == other.damage
    }
}

impl Eq for AreaIndex {}

impl AreaIndex {
    /// An empty index of `area` in an image of `image_sectors` sectors: its frontier is the
    /// area's first audio sector.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if the interval is not 1 to [`MAX_INTERVAL`].
    pub fn new(area: &Area, image_sectors: u64, options: IndexOptions) -> Result<Self, Error> {
        if !(1..=MAX_INTERVAL).contains(&options.interval) {
            return Err(Error::InvalidArgument("seek index interval must be 1 to 65536"));
        }
        let (start, end) = audio_sector_range(area, image_sectors);
        Ok(AreaIndex {
            key: AreaKey::new(area, image_sectors),
            start,
            end,
            interval: options.interval,
            inline_budget: options.inline_budget,
            checkpoints: Vec::new(),
            stored: Stored::default(),
            end_state: None,
            malformed: Vec::new(),
            image_id: None,
            claims: Vec::new(),
            provisional: std::collections::BTreeMap::new(),
            events: Vec::new(),
            samples: Vec::new(),
            hint_spacing: options.hint_spacing,
            max_hints: options.max_hints.min(MAX_HINTS),
            fingerprint: None,
            fingerprint_checked: false,
            confirmed: Vec::new(),
            damage: std::sync::Arc::default(),
        })
    }

    /// The options the index was made with.
    pub fn options(&self) -> IndexOptions {
        IndexOptions {
            interval: self.interval,
            inline_budget: self.inline_budget,
            hint_spacing: self.hint_spacing,
            max_hints: self.max_hints,
        }
    }

    /// The LSN up to which the index holds the scan's state: the area's first audio sector
    /// for an empty index, one past its last for a complete one.
    pub fn frontier(&self) -> u64 {
        if self.end_state.is_some() {
            self.end
        } else {
            self.checkpoint_lsn(self.checkpoints.len().saturating_sub(1))
        }
    }

    /// Whether the index covers the whole area: every range can then be opened from it.
    pub fn is_complete(&self) -> bool {
        self.end_state.is_some()
    }

    /// The number of checkpoints held.
    pub fn checkpoint_count(&self) -> usize {
        self.checkpoints.len()
    }

    /// The bytes the index holds, for the caller's accounting (see [Memory](Self#memory)).
    pub fn memory(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.checkpoints.capacity() * std::mem::size_of::<Checkpoint>()
            + self.stored.memory()
            + self.malformed.capacity() * std::mem::size_of::<u32>()
            + self.samples.capacity() * std::mem::size_of::<(u32, u32)>()
            + self.confirmed.capacity() * std::mem::size_of::<(u32, u32, u64)>()
            + self.damage.memory()
    }

    /// This index without its exact checkpoints (an empty frontier) but with its seek hints,
    /// saved confirmations and TOC fingerprint: a few kilobytes to save for an area instead of
    /// about 24 bytes per interval, for a caller that keeps many discs' state and accepts
    /// provisional (or, from saved confirmations, confirmed) readings after a remount.
    pub fn without_checkpoints(&self) -> AreaIndex {
        AreaIndex { samples: self.samples.clone(), confirmed: self.confirmed.clone(), ..self.empty_clone() }
    }

    /// A copy of the key, options, image and fingerprint, with nothing recorded.
    fn empty_clone(&self) -> AreaIndex {
        AreaIndex {
            key: self.key,
            start: self.start,
            end: self.end,
            interval: self.interval,
            inline_budget: self.inline_budget,
            checkpoints: Vec::new(),
            stored: Stored::default(),
            end_state: None,
            malformed: Vec::new(),
            image_id: self.image_id,
            claims: Vec::new(),
            provisional: std::collections::BTreeMap::new(),
            events: Vec::new(),
            samples: Vec::new(),
            hint_spacing: self.hint_spacing,
            max_hints: self.max_hints,
            fingerprint: self.fingerprint,
            fingerprint_checked: self.fingerprint_checked,
            confirmed: Vec::new(),
            damage: std::sync::Arc::default(),
        }
    }

    /// The provisional starts confirmed and kept (see [Saved
    /// confirmations](Self#saved-confirmations)).
    pub fn confirmation_count(&self) -> usize {
        self.confirmed.len()
    }

    /// Keeps that a provisional reading from `lsn` for positions `u` or more was confirmed
    /// (4.2 item 9), with the digest of sector `lsn`: the smallest `u` per sector, at most
    /// [`IndexOptions::max_hints`] of them (the lowest sectors go first), and only for an
    /// index bound to a disc's TOC.
    fn keep_confirmation(&mut self, lsn: u64, u: u32, digest: u64) {
        let Ok(lsn) = u32::try_from(lsn) else { return };
        if !self.fingerprint_checked || self.max_hints == 0 {
            return;
        }
        match self.confirmed.binary_search_by_key(&lsn, |c| c.0) {
            Ok(i) if self.confirmed[i].2 == digest => self.confirmed[i].1 = self.confirmed[i].1.min(u),
            Ok(i) => self.confirmed[i] = (lsn, u, digest),
            Err(i) => self.confirmed.insert(i, (lsn, u, digest)),
        }
        if self.confirmed.len() > self.max_hints {
            self.confirmed.remove(0);
        }
    }

    /// The saved confirmation of a provisional start at `lsn` for positions `u` or more:
    /// the digest sector `lsn` must have (4.2 item 9: established for `u_L <= u`).
    pub(crate) fn confirmation(&self, lsn: u64, u: u32) -> Option<u64> {
        if !self.fingerprint_checked {
            return None;
        }
        let lsn = u32::try_from(lsn).ok()?;
        let i = self.confirmed.binary_search_by_key(&lsn, |c| c.0).ok()?;
        let (_, u_l, digest) = self.confirmed[i];
        (u_l <= u).then_some(digest)
    }

    /// The seek hints held (see [Seek hints](Self#seek-hints)).
    pub fn hint_count(&self) -> usize {
        self.samples.len()
    }

    /// A recorder of seek hints for a cursor made from this index, if it keeps any.
    pub(crate) fn hint_recorder(&self) -> Option<Box<HintRecorder>> {
        (self.hint_spacing > 0 && self.max_hints > 0).then(|| {
            Box::new(HintRecorder {
                spacing: self.hint_spacing,
                last: None,
                list: Vec::new(),
                tail: None,
                flushed: false,
            })
        })
    }

    /// Takes seek hints a cursor recorded (spaced as it recorded them, plus where its reading
    /// ended): merged by sector, and, past [`IndexOptions::max_hints`], thinned to three
    /// quarters of it (see [`AreaIndex::thin_hints`]).
    pub(crate) fn add_hints(&mut self, list: Vec<(u32, u32)>) {
        if list.is_empty() || self.max_hints == 0 {
            return;
        }
        let (start, end) = (self.start, self.end);
        let after = self.samples.last().map_or(0, |s| u64::from(s.0) + 1);
        let sorted = list.windows(2).all(|w| w[0].0 < w[1].0);
        let ahead = sorted && list.first().is_some_and(|s| u64::from(s.0) >= after);
        self.samples.extend(list.into_iter().filter(|&(l, _)| (start..end).contains(&u64::from(l))));
        if !ahead {
            self.samples.sort_unstable_by_key(|s| s.0);
            self.samples.dedup_by_key(|s| s.0);
        }
        if self.samples.len() > self.max_hints {
            // Down to three quarters, so that a long reading thins rarely.
            self.thin_hints(self.max_hints - self.max_hints / 4);
        }
    }

    /// Keeps at most `most` seek hints, dropping those closest (in frames) to the one before
    /// them: the regions read keep a hint each, and long reads get sparser.
    pub(crate) fn thin_hints(&mut self, most: usize) {
        let excess = self.samples.len().saturating_sub(most);
        if excess == 0 {
            return;
        }
        let gap = |i: usize| match i.checked_sub(1).map(|p| self.samples[p].1) {
            Some(p) if p < self.samples[i].1 => self.samples[i].1 - p,
            _ => u32::MAX,
        };
        let mut order: Vec<(u32, usize)> = (0..self.samples.len()).map(|i| (gap(i), i)).collect();
        order.sort_unstable();
        let mut drop = vec![false; self.samples.len()];
        for &(_, i) in order.iter().take(excess) {
            drop[i] = true;
        }
        let mut i = 0;
        self.samples.retain(|_| {
            i += 1;
            !drop[i - 1]
        });
    }

    /// Drops the seek hints: one did not match the image.
    pub(crate) fn drop_hints(&mut self) {
        self.samples = Vec::new();
    }

    /// The seek hint to begin a range `[first, end)` at (see [Seek hints](Self#seek-hints)):
    /// among the samples at most [`HINT_REACH`] frames below `first`, the one with the
    /// largest frame number (the last of those, if several) of a reading confirmed for
    /// `first` ([Saved confirmations](Self#saved-confirmations)) if any, else of all, and the end of the read to make
    /// there: through the first later sample numbered `end` or more, if at most
    /// [`HINT_REACH`] frames past it (`true`), or else the
    /// range's frames at the density of the samples before it (at least the area's average
    /// over `playtime` frames), plus a quarter and a few sectors (`false`).
    pub(crate) fn hint(&self, first: u32, end: u32, playtime: u32) -> Option<(u64, u32, u64, bool)> {
        let below =
            || self.samples.iter().enumerate().filter(|(_, s)| s.1 < first && first - s.1 <= HINT_REACH);
        // A hint whose reading was confirmed for this range first (4.2 item 9), then the
        // nearest.
        let (i, &(lsn, t)) = below()
            .filter(|(_, s)| self.confirmation(u64::from(s.0), first).is_some())
            .max_by_key(|(_, s)| (s.1, s.0))
            .or_else(|| below().max_by_key(|(_, s)| (s.1, s.0)))?;
        let lsn = u64::from(lsn);
        let next = self.samples[i + 1..].iter().find(|s| s.1 >= end);
        if let Some(&(l, _)) = next.filter(|s| s.1 - end <= HINT_REACH) {
            return Some((lsn, t, u64::from(l) + 1, true));
        }
        // From the last sample of this run below `end` (the range's sectors already read
        // there), at the density between the hint and it, or before the hint.
        let run = self.samples[i + 1..].iter().take_while(|s| s.1 > t && s.1 < end).last().copied();
        let (from, from_t) = run.map_or((lsn, t), |(l, n)| (u64::from(l), n));
        let average = (self.end - self.start, playtime.max(1));
        let local = match run {
            Some((l, n)) if n - t >= 3 => Some((u64::from(l) - lsn, n - t)),
            _ => i
                .checked_sub(1)
                .map(|p| self.samples[p])
                .filter(|&(pl, pt)| u64::from(pl) < lsn && pt < t)
                .map(|(pl, pt)| (lsn - u64::from(pl), t - pt)),
        };
        // The larger density: reading a few sectors too many costs less than another call.
        let (s, f) = match local {
            Some(l) if u128::from(l.0) * u128::from(average.1) > u128::from(average.0) * u128::from(l.1) => l,
            _ => average,
        };
        let span = u128::from(end - from_t) * u128::from(s) / u128::from(f.max(1));
        let span = u64::try_from(span + span / 4 + 4).unwrap_or(u64::MAX);
        Some((lsn, t, from.saturating_add(span), false))
    }

    /// Sets the disc's TOC fingerprint, or checks it against the one the index has.
    pub(crate) fn bind_fingerprint(&mut self, fingerprint: u64) -> Result<(), Error> {
        match self.fingerprint {
            Some(f) if f != fingerprint => {
                Err(Error::InvalidArgument("seek index of another disc (TOC differs)"))
            }
            _ => {
                self.fingerprint = Some(fingerprint);
                self.fingerprint_checked = true;
                Ok(())
            }
        }
    }

    /// Reads the area on from the frontier, about `max_sectors` sectors (at least to the
    /// next checkpoint, so that each call makes progress; plus a frame under assembly
    /// replayed to resume there, and up to the next read chunk), and
    /// records its checkpoints: whether the index is now complete. Building an index
    /// ahead of the reads that use it ("eager") costs one pass over the area in all
    /// (specification 7, 7.1 item 3), which can be split into calls of any size, for
    /// example on another thread with an image of its own; [`AreaIndex::merge`] then joins
    /// that index with one the reads of the first thread filled ([`AreaIndex::absorb`]).
    /// The index is of `image` from then on (see [One index per image](Self#one-index-per-image)).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `image` has another sector count than the index's, or
    /// is another image than the one the index was built from in this process;
    /// [`Error::Io`] if a read fails. The checkpoints recorded before stay.
    /// [`Error::SectorUnreadable`] once the pass reaches an unreadable sector
    /// ([`crate::UnreadableSectors`]): no checkpoint is recorded at or past it, so the index
    /// cannot be completed while it stays marked ([`AreaIndex::extend_past_marks`] builds
    /// the state past it instead).
    pub fn extend<R: Read + Seek>(&mut self, image: &mut Image<R>, max_sectors: u64) -> Result<bool, Error> {
        if image.sector_count() != self.key.image_sectors {
            return Err(Error::InvalidArgument("seek index of another image size"));
        }
        if self.image_id.is_some_and(|id| id != image.id()) {
            return Err(Error::InvalidArgument("seek index of another image"));
        }
        // Of this image from now on, even if there is nothing left to read.
        self.image_id = Some(image.id());
        if self.is_complete() {
            self.verify(image)?;
            return Ok(true);
        }
        // No seek hints: they are of what a caller read, which a pass would crowd out.
        let mut cursor = AreaCursor::resume(self, u32::MAX);
        cursor.for_index();
        // Past the next boundary, which is recorded when its sector is read.
        let next = self.checkpoint_lsn(self.checkpoints.len());
        let mut stop = self.frontier().saturating_add(max_sectors).max(next.saturating_add(1));
        // A checkpoint needs the sectors before it and its own (#435): none is recorded at
        // or past an unreadable sector the pass would read.
        let (_, end) = self.key.audio_sector_range();
        if let Some(lsn) = image.unreadable_sectors().first_in(cursor.scan_lsn(), end) {
            if lsn <= next {
                // The readings the index reaches are checked all the same.
                self.verify(image)?;
                return Err(Error::SectorUnreadable { lsn });
            }
            stop = stop.min(lsn);
        }
        let scanned = cursor.scan_to(image, stop);
        if let ResumedFrom::Discarded { .. } = cursor.resumed_from() {
            return Err(Error::InvalidArgument("seek index does not match the image"));
        }
        // A cursor of this index joins it.
        self.take_from(&cursor)?;
        scanned?;
        if let Some(lsn) = cursor.damaged() {
            // The reader reported it during the pass.
            self.verify(image)?;
            return Err(Error::SectorUnreadable { lsn });
        }
        self.verify(image)?;
        Ok(self.is_complete())
    }

    pub(crate) fn key(&self) -> AreaKey {
        self.key
    }

    /// Whether the index is of `area` in an image of `image_sectors` sectors.
    pub(crate) fn check_key(&self, area: &Area, image_sectors: u64) -> Result<(), Error> {
        if self.key != AreaKey::new(area, image_sectors) {
            return Err(Error::InvalidArgument("seek index of another area or image"));
        }
        Ok(())
    }

    fn checkpoint_lsn(&self, j: usize) -> u64 {
        self.start + j as u64 * u64::from(self.interval)
    }

    /// The number of boundaries of the area, `ceil((end - start) / K)`.
    fn boundaries(&self) -> usize {
        (self.end - self.start).div_ceil(u64::from(self.interval)) as usize
    }

    /// Where a cursor of the range starting at frame `first` starts: the last checkpoint
    /// with `a <= first` (`a` grows with the LSN), or after the end when no frame at or
    /// after `first` is accepted.
    pub(crate) fn plan(&self, first: u32) -> Plan<'_> {
        if let Some(end) = self.end_state.filter(|e| first >= e.next_acceptable) {
            return Plan::End(end);
        }
        let j = self.checkpoints.partition_point(|c| c.next_acceptable <= first);
        let Some(j) = j.checked_sub(1) else { return Plan::Start };
        let checkpoint = self.checkpoints[j];
        let held = self.stored.get(j as u32);
        Plan::At { lsn: self.checkpoint_lsn(j), checkpoint, held }
    }

    /// The resume plan at checkpoint `j`, which must exist.
    pub(crate) fn plan_at(&self, j: usize) -> Plan<'_> {
        let checkpoint = self.checkpoints[j];
        Plan::At { lsn: self.checkpoint_lsn(j), checkpoint, held: self.stored.get(j as u32) }
    }

    /// The number of the last checkpoint at or before `lsn` (which must not lie past the
    /// frontier): `None` if there is none.
    pub(crate) fn checkpoint_before(&self, lsn: u64) -> Option<usize> {
        let j = ((lsn.checked_sub(self.start)?) / u64::from(self.interval)) as usize;
        (!self.checkpoints.is_empty()).then(|| j.min(self.checkpoints.len() - 1))
    }

    /// Whether `malformed` can be the malformed sectors a scan keeps below `below` (its
    /// first [`MAX_MALFORMED_WARNINGS`]) when it counted `total` there and the counts
    /// `at` (LSN, malformed count, by increasing LSN) at sectors before: increasing, below
    /// `below`, and as many below each of those sectors as counted there (up to
    /// [`MAX_MALFORMED_WARNINGS`]), as a scan counts and keeps them together. Loading
    /// requires it of an index's checkpoints and end state, and of a damage record's
    /// checkpoints (#461); whatever joins either keeps it.
    pub(crate) fn malformed_fit(
        malformed: &[u32],
        at: impl IntoIterator<Item = (u64, u64)>,
        below: u64,
        total: u64,
    ) -> bool {
        let max = MAX_MALFORMED_WARNINGS as u64;
        malformed.len() as u64 == total.min(max)
            && malformed.last().is_none_or(|&m| u64::from(m) < below)
            && malformed.windows(2).all(|w| w[0] < w[1])
            && at.into_iter().all(|(lsn, counted)| {
                malformed.partition_point(|&m| u64::from(m) < lsn) as u64 == counted.min(max)
            })
    }

    /// The malformed sectors before `lsn`, which must not lie past the frontier.
    pub(crate) fn malformed_below(&self, lsn: u64) -> impl Iterator<Item = u32> + '_ {
        self.malformed.iter().copied().take_while(move |&m| u64::from(m) < lsn)
    }

    /// A recorder of the checkpoints past the frontier, for a cursor that starts at `from`
    /// (at or before the frontier).
    pub(crate) fn recorder(&self, from: u64) -> Option<Box<Recorder>> {
        if self.end_state.is_some() {
            return None;
        }
        let first = self.checkpoints.len();
        Some(Box::new(Recorder {
            key: self.key,
            interval: self.interval,
            first: first as u32,
            next: self.checkpoint_lsn(first),
            from,
            // The cursor's own bound; this index charges only what it adds when it takes
            // the frames (a frame it holds a prefix of costs its growth).
            budget: self.inline_budget,
            checkpoints: Vec::new(),
            stored: Stored::default(),
            end_state: None,
            kept: false,
            halted: false,
        }))
    }

    /// Takes the checkpoints `cursor` recorded past this index's frontier (any of
    /// [`crate::AreaCursor`], [`crate::TrackCursor`] or [`crate::TrackAudioCursor`]); a
    /// cursor made without an index recorded none. Checkpoints the index already holds
    /// are compared, not added. Frames under assembly past the inline budget are not
    /// stored: those checkpoints are replayed instead. The cursor then drops what it
    /// recorded (absorbing it again costs nothing until it records more), and the index
    /// is of the cursor's image from then on (see [One index per
    /// image](Self#one-index-per-image)). Damage checkpoints (see [Unreadable
    /// sectors](crate::seek#unreadable-sectors)) that do not continue the index's damage
    /// record, or whose malformed count is not that of the malformed sectors the record
    /// would keep, are not taken (#458, #461), and the record stays as it is. Of a
    /// provisional cursor ([`SeekPolicy::Speculative`]) the index also takes its reading, to
    /// check ([`AreaIndex::verify`]), and its seek hints and provisional checkpoints; a
    /// cursor made without an index is taken by an index of its area of any interval, but
    /// its provisional checkpoints, numbered by [`DEFAULT_INTERVAL`], only by an index of
    /// that interval.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`], with the index unchanged:
    /// - if the cursor read another image than the one this index was built from in this
    ///   process (it then stops recording);
    /// - if it holds a provisional reading, seek hints or provisional checkpoints and is of
    ///   another area or image size, or was made from an index of another interval (#476),
    ///   or holds damage checkpoints of another area, image size or interval (#496): the
    ///   cursor is then left as it was, for the index it belongs to;
    /// - if it was made from an index of another area, image size or interval, if its
    ///   checkpoints do not join this index's (it started past the frontier), or if they
    ///   differ from those held, do not continue them or count other malformed sectors
    ///   than the index would keep (another image with the same key, or a loaded index
    ///   whose checkpoints are not of this image).
    ///
    /// A cursor with nothing to take (no checkpoints, no damage checkpoints and nothing
    /// provisional, such as one made from a complete index that met no unreadable sector)
    /// returns `Ok(())` whatever its area or interval: the index is unchanged, and the cursor
    /// loses nothing.
    pub fn absorb(&mut self, cursor: &mut impl crate::audio::SeekCursor) -> Result<(), Error> {
        let cursor = crate::audio::sealed::Sealed::area_cursor_mut(cursor);
        let checked = self.check_provisional(cursor).and_then(|()| self.check_damage(cursor));
        match checked.and_then(|()| self.take_from(cursor)) {
            Ok(()) => {
                Self::drain(cursor);
                self.take_provisional(cursor);
                Ok(())
            }
            Err(e) => {
                if self.of_another_image(cursor) {
                    cursor.stop_recording();
                }
                Err(e)
            }
        }
    }

    /// Refuses, before anything is taken, a cursor holding a provisional reading, seek hints
    /// or provisional checkpoints this index cannot take: one of another area or image size,
    /// one made from an index of another interval, or one that read another image (#476).
    /// [`AreaIndex::take_from`] checks these only for a cursor that records checkpoints. A
    /// cursor made without an index is taken by an index of its area of any interval; its
    /// provisional checkpoints only by one of [`DEFAULT_INTERVAL`] (see
    /// [`AreaIndex::take_provisional`]).
    fn check_provisional(&self, cursor: &AreaCursor) -> Result<(), Error> {
        if !cursor.has_provisional() {
            return Ok(());
        }
        if cursor.key() != self.key || cursor.index_interval().is_some_and(|k| k != self.interval) {
            return Err(Error::InvalidArgument("cursor of another area, image size or seek interval"));
        }
        if self.of_another_image(cursor) {
            return Err(Error::InvalidArgument("cursor of another image than the seek index's"));
        }
        Ok(())
    }

    /// Refuses, before anything is taken, a cursor with damage checkpoints of another area,
    /// image size or interval (#496): [`AreaIndex::take_from`] would take none of them, and
    /// draining the cursor would then lose them for the index it belongs to. Its image is
    /// checked by `take_from`, before anything is taken.
    fn check_damage(&self, cursor: &AreaCursor) -> Result<(), Error> {
        match cursor.damage_recorder().filter(|d| d.has_news()) {
            Some(d) if !self.damage_fits(d) => {
                Err(Error::InvalidArgument("cursor of another area, image size or seek interval"))
            }
            _ => Ok(()),
        }
    }

    /// Whether `cursor` read another image than the one this index is of.
    fn of_another_image(&self, cursor: &AreaCursor) -> bool {
        matches!((self.image_id, cursor.image_id()), (Some(a), Some(b)) if a != b)
    }

    /// Forgets the image this index was built from, as for an index loaded from bytes:
    /// the next cursor it takes checkpoints from, or the next `extend`, sets it again.
    pub(crate) fn forget_image(&mut self) {
        self.image_id = None;
    }

    /// [`AreaIndex::absorb`] without draining the cursor.
    pub(crate) fn take_from(&mut self, cursor: &AreaCursor) -> Result<(), Error> {
        let damage = cursor.damage_recorder().filter(|d| d.has_news());
        if cursor.recorder().is_none() && damage.is_none() {
            return Ok(());
        }
        if self.of_another_image(cursor) {
            return Err(Error::InvalidArgument("cursor of another image than the seek index's"));
        }
        if let Some(r) = cursor.recorder() {
            self.take_checkpoints(cursor, r)?;
        }
        if let Some(d) = damage {
            self.take_damage(d, cursor.warnings().iter().filter_map(|w| w.lsn));
        }
        if self.image_id.is_none() {
            self.image_id = cursor.image_id();
        }
        self.prune_provisional();
        Ok(())
    }

    /// The checkpoints `r`, the recorder of `cursor`, holds (see [`AreaIndex::take_from`]).
    fn take_checkpoints(&mut self, cursor: &AreaCursor, r: &Recorder) -> Result<(), Error> {
        if r.key != self.key || r.interval != self.interval {
            return Err(Error::InvalidArgument("cursor of another area, image size or seek interval"));
        }
        if r.from > self.frontier() || r.first as usize > self.checkpoints.len() {
            return Err(Error::InvalidArgument("cursor's checkpoints do not join the seek index"));
        }
        let have = self.checkpoints.len();
        for (i, c) in r.checkpoints.iter().enumerate() {
            let j = r.first as usize + i;
            if j < have && self.checkpoints[j].next_acceptable != c.next_acceptable
                || j < have && self.checkpoints[j].malformed_before != c.malformed_before
            {
                return Err(Error::InvalidArgument("cursor's checkpoints differ from the seek index"));
            }
        }
        if matches!((self.end_state, r.end_state), (Some(a), Some(b)) if a != b) {
            return Err(Error::InvalidArgument("cursor's end state differs from the seek index"));
        }
        let skip = have - r.first as usize;
        // `a` and the malformed count never decrease along a scan (specification 4, 4.5
        // item 1): what the cursor adds must continue the last checkpoint held. A loaded
        // index's checkpoints are not all checked against the image (a cursor that starts
        // before one never compares it), so a forged one can be ahead of the cursor's scan;
        // taking the scan's then would leave an index that saves to bytes loading refuses.
        let added = r.checkpoints.get(skip).map(|c| (c.next_acceptable, c.malformed_before));
        let added = added.or(r.end_state.map(|e| (e.next_acceptable, e.malformed)));
        if let (Some(p), Some((a, m))) = (self.checkpoints.last(), added) {
            if a < p.next_acceptable || m < p.malformed_before {
                return Err(Error::InvalidArgument("cursor's checkpoints differ from the seek index"));
            }
        }
        // The malformed sectors the index keeps from then on, the cursor's warnings if its
        // frontier moves: as many below each checkpoint as it counts, as loading requires
        // (#461). A scan's count and warnings grow together; a cursor whose scan does not
        // agree with the index's (a loaded index forged consistent, but not of this image)
        // is refused.
        let old_frontier = self.frontier();
        let count = have + r.checkpoints.len().saturating_sub(skip);
        let complete = r.end_state.filter(|_| count == self.boundaries());
        let end_state = complete.or(self.end_state);
        let frontier =
            if end_state.is_some() { self.end } else { self.checkpoint_lsn(count.saturating_sub(1)) };
        let malformed =
            (frontier > old_frontier && self.malformed.len() < MAX_MALFORMED_WARNINGS).then(|| {
                // The cursor's warnings are those of a scan from the first sector.
                cursor
                    .warnings()
                    .iter()
                    .filter_map(|w| w.lsn)
                    .take_while(|&m| u64::from(m) < frontier)
                    .take(MAX_MALFORMED_WARNINGS)
                    .collect::<Vec<_>>()
            });
        if let Some(m) = &malformed {
            // The checkpoints held count the malformed sectors kept now below them; those
            // added, and the end state, count those the cursor found.
            let last = r.checkpoints.get(skip..).and_then(<[_]>::last).or(self.checkpoints.last());
            let counted = end_state.map_or_else(|| last.map_or(0, |c| c.malformed_before), |e| e.malformed);
            let held = m.partition_point(|&x| u64::from(x) < old_frontier);
            let added = r.checkpoints.iter().enumerate().skip(skip);
            let added = added.map(|(i, c)| (self.checkpoint_lsn(r.first as usize + i), c.malformed_before));
            if m[..held] != self.malformed[..] || !Self::malformed_fit(m, added, frontier, counted) {
                return Err(Error::InvalidArgument("cursor's checkpoints differ from the seek index"));
            }
        }
        for (i, c) in r.checkpoints.iter().enumerate().skip(skip) {
            let j = r.first + i as u32;
            // A frame under assembly past the budget is replayed from its first sector
            // instead: still exact.
            let start = self.checkpoint_lsn(j as usize) - u64::from(c.back);
            self.stored.take(&r.stored, j, start, self.inline_budget);
            self.checkpoints.push(*c);
        }
        if complete.is_some() {
            self.end_state = complete;
        }
        debug_assert_eq!(self.frontier(), frontier);
        if let Some(m) = malformed {
            self.malformed = m;
        }
        Ok(())
    }
}

impl AreaIndex {
    /// [`AreaIndex::absorb`], then drops what `cursor` recorded, so that absorbing it
    /// again costs nothing until it records more; a cursor whose checkpoints cannot join
    /// this index stops recording.
    pub(crate) fn absorb_drain(&mut self, cursor: &mut AreaCursor) {
        if self.take_from(cursor).is_err() {
            cursor.stop_recording();
            return;
        }
        Self::drain(cursor);
        self.take_provisional(cursor);
    }

    /// Drops what `cursor` recorded, once taken: it records on from there.
    pub(crate) fn drain(cursor: &mut AreaCursor) {
        if let Some(d) = cursor.damage_recorder_mut() {
            d.checkpoints.clear();
        }
        if let Some(r) = cursor.recorder_mut() {
            if r.end_state.is_some() {
                cursor.stop_recording();
            } else {
                r.first += r.checkpoints.len() as u32;
                r.checkpoints.clear();
                r.stored = Stored::default();
            }
        }
    }

    /// The LSN a cursor of positions `first` or more would start at, `None` for one that
    /// reads nothing.
    pub(crate) fn plan_lsn(&self, first: u32) -> Option<u64> {
        match self.plan(first) {
            Plan::Start => Some(self.start),
            Plan::At { lsn, .. } => Some(lsn),
            Plan::End(_) => None,
        }
    }

    /// The checkpoint interval.
    pub(crate) fn interval(&self) -> u32 {
        self.interval
    }
}

impl AreaIndex {
    /// The provisional readings waiting to be checked ([`AreaIndex::verify`]).
    pub fn pending_claim_count(&self) -> usize {
        self.claims.len()
    }

    /// Takes the verdicts on provisional readings reached since the last call (see
    /// [`AreaIndex::verify`]). A verdict is held once, but a clone holds a copy of those not
    /// yet taken: take them from one of the two. [`crate::Disc::seek_index`] gives a copy
    /// with none, since a disc hands them to [`crate::Disc::take_seek_events`].
    pub fn take_events(&mut self) -> Vec<SeekEvent> {
        std::mem::take(&mut self.events)
    }

    /// Whether the exact checkpoints reach the sector `lsn` of a provisional reading.
    fn reaches(&self, lsn: u64) -> bool {
        lsn != 0 && lsn <= self.frontier() && lsn < self.end
    }

    /// Whether [`AreaIndex::verify`] has a provisional reading to settle.
    pub(crate) fn has_reached_claims(&self) -> bool {
        self.claims.iter().any(|c| c.verdict().is_none() && self.reaches(c.lsn()))
    }

    /// Takes from `cursor` its provisional reading, to check, and the provisional
    /// checkpoints it recorded past the frontier: only for a cursor of this index's image.
    pub(crate) fn take_provisional(&mut self, cursor: &mut AreaCursor) {
        // Provisional readings and checkpoints are of the image the cursor read: an index
        // of another image refuses them, and one of no image yet is of that one from now on
        // (see One index per image), so that no other image can check them.
        match (self.image_id, cursor.image_id()) {
            (Some(id), Some(c)) if c != id => return,
            (None, Some(c)) if cursor.has_news() => self.image_id = Some(c),
            _ => {}
        }
        if let Some(claim) = cursor.unregistered_claim() {
            if self.claims.len() >= MAX_CLAIMS {
                let old = self.claims.remove(0);
                if old.settle(Verdict::Unverified) {
                    queue_events(&mut self.events, [old.event()]);
                }
            }
            self.claims.push(claim);
        }
        if cursor.hints_stale() {
            self.drop_hints();
        }
        self.add_hints(cursor.take_hints());
        let frontier = self.frontier();
        let most = self.boundaries();
        // Only boundaries of this index's interval (a cursor made without an index numbers
        // them by the default one).
        let numbered = cursor.provisional_interval() == Some(u64::from(self.interval));
        for (lsn, p) in cursor.take_provisional_checkpoints() {
            if numbered && lsn > frontier && self.provisional.len() < most {
                self.provisional.insert(lsn, p);
            }
        }
    }

    /// Drops the oldest pending readings past [`MAX_CLAIMS`], as unverified.
    pub(crate) fn cap_claims(&mut self) {
        while self.claims.len() > MAX_CLAIMS {
            let old = self.claims.remove(0);
            if old.settle(Verdict::Unverified) {
                queue_events(&mut self.events, [old.event()]);
            }
        }
    }

    /// Drops what the exact checkpoints now cover.
    fn prune_provisional(&mut self) {
        let frontier = self.frontier();
        self.provisional.retain(|&lsn, _| lsn > frontier);
    }

    /// A provisional start for positions `u` or more from the provisional checkpoints: the
    /// last one whose reading had delivered no frame numbered `u` or more and whose frame
    /// under assembly is none or numbered below `u` (so that, as far as that reading saw,
    /// (a) and (b) of 4.2 item 8 hold there), if a later one had delivered such a frame (so
    /// that `u` lies within what they cover), the two in one run of consecutive boundaries
    /// (one reading's: otherwise the first could lie at the end of a reading far before `u`).
    pub(crate) fn plan_provisional(&self, u: u32) -> Option<(u64, Provisional)> {
        let mut best = None;
        let mut prev: Option<u64> = None;
        for (&lsn, &p) in &self.provisional {
            if prev.is_some_and(|q| q + u64::from(self.interval) != lsn) {
                best = None;
            }
            prev = Some(lsn);
            if p.seen > u {
                return best;
            }
            if p.under.is_none_or(|n| n < u) {
                best = Some((lsn, p));
            }
        }
        None
    }

    /// Checks the provisional readings that the exact checkpoints now reach (specification
    /// 4, 4.2 item 8): for each, the state at its `L` of a reader from the first sector,
    /// rebuilt from the checkpoint at or before `L` (at most a short replay plus the
    /// interval in sectors read through `image`). A reading is confirmed when (a) that
    /// reader's next acceptable frame number at `L` is at most `u` and (b) its frame under
    /// assembly there is none or numbered below `u`, and refuted ("possibly different")
    /// otherwise; its cursors see the verdict at once ([`crate::TrackCursor::speculation`]),
    /// and it becomes an event ([`AreaIndex::take_events`]). Refutations are logged at
    /// warning level. A confirmed reading is kept, with the digest of its sector `L` (one
    /// more sector read), for later readings from `L` (see [Saved
    /// confirmations](AreaIndex#saved-confirmations)). Returns the number of readings
    /// settled. [`AreaIndex::extend`] does
    /// this itself.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `image` has another sector count than the index's, or
    /// is another image than the index's (see [One index per
    /// image](AreaIndex#one-index-per-image)); [`Error::Io`] if a read fails (the readings
    /// not yet checked stay pending).
    pub fn verify<R: Read + Seek>(&mut self, image: &mut Image<R>) -> Result<usize, Error> {
        if image.sector_count() != self.key.image_sectors {
            return Err(Error::InvalidArgument("seek index of another image size"));
        }
        if self.image_id.is_some_and(|id| id != image.id()) {
            return Err(Error::InvalidArgument("seek index of another image"));
        }
        // Checked against this image: the index is of it from now on.
        self.image_id = Some(image.id());
        let mut settled = 0;
        let mut i = 0;
        // The unreadable sector that stops the frontier, if one does: no checkpoint lies at
        // or past it (#435).
        let (s0, end) = self.key.audio_sector_range();
        let next = self.checkpoint_lsn(self.checkpoints.len());
        let blocked = image.unreadable_sectors().first_in(s0, end).filter(|&b| b <= next);
        while i < self.claims.len() {
            let claim = std::sync::Arc::clone(&self.claims[i]);
            let lsn = claim.lsn();
            if claim.verdict().is_some() {
                self.claims.remove(i);
                continue;
            }
            // A reading with an unreadable sector before its `L` or at it is never checked
            // (#435): its exact reading has lost positions that the provisional one cannot
            // know of, and no pass records state past the sector.
            let marked = lsn != 0 && image.unreadable_sectors().first_in(s0, lsn.saturating_add(1)).is_some();
            // Past the frontier, but before the unreadable sector that stops it: the state
            // at `lsn` is a replay of at most an interval from the frontier's checkpoint.
            let stuck = lsn != 0 && lsn < self.end && blocked.is_some_and(|b| lsn < b);
            if !marked && !stuck && !self.reaches(lsn) {
                i += 1;
                continue;
            }
            // A reading of another image is never checked against this one.
            let foreign = claim.image().is_some_and(|id| id != image.id());
            let verdict = match if foreign || marked { None } else { AreaCursor::state_at(self, lsn, image)? }
            {
                None => Verdict::Unverified,
                Some((a, held, _)) => {
                    let u = claim.first;
                    if a <= u && held.is_none_or(|g| g < u) {
                        if self.fingerprint_checked && lsn < self.end {
                            match crate::audio::read_sector(image, lsn) {
                                Ok(sector) => {
                                    self.keep_confirmation(lsn, u, digest(&sector));
                                    Verdict::Confirmed
                                }
                                // Unreadable now (#435): its positions may be lost.
                                Err(Error::SectorUnreadable { .. }) => Verdict::Unverified,
                                Err(e) => return Err(e),
                            }
                        } else {
                            Verdict::Confirmed
                        }
                    } else {
                        Verdict::Refuted { exact_from: a.max(held.map_or(0, |g| g.saturating_add(1))) }
                    }
                }
            };
            self.claims.remove(i);
            if claim.settle(verdict) {
                settled += 1;
                let event = claim.event();
                match event.speculation {
                    Speculation::Refuted { first, last_returned, exact_from, .. } => sb_log!(
                        image.log(),
                        Warn,
                        "area {}: provisional reading from LSN {lsn} for frames {first}.. possibly different \
                         from the specification below frame {exact_from} (4.2 item 8; returned up to {:?})",
                        claim.slot,
                        last_returned
                    ),
                    _ => sb_log!(
                        image.log(),
                        Debug,
                        "area {}: provisional reading from LSN {lsn}: {:?}",
                        claim.slot,
                        event.speculation
                    ),
                }
                queue_events(&mut self.events, [event]);
            }
        }
        Ok(settled)
    }
}

/// The seek indexes a [`crate::Disc`] keeps, one per slot, each behind its own lock so that
/// cursors can be made and continued through `&Disc`: a read lock while a cursor is made
/// from an index, a write lock while checkpoints are taken into it. No log sink runs under
/// either. Kept apart from the rest of the disc so that discs sharing an image can share
/// it.
#[derive(Debug, Default)]
pub(crate) struct SeekIndexes {
    indexes: [std::sync::RwLock<Option<AreaIndex>>; 2],
    /// Verdicts on provisional readings, for [`crate::Disc::take_seek_events`].
    events: [std::sync::Mutex<Vec<SeekEvent>>; 2],
}

impl SeekIndexes {
    fn at(slot: crate::Slot) -> usize {
        match slot {
            crate::Slot::TwoChannel => 0,
            crate::Slot::Multichannel => 1,
        }
    }

    /// Runs `f` on the index of `slot`, if one is kept, under a read lock.
    pub(crate) fn read<T>(&self, slot: crate::Slot, f: impl FnOnce(Option<&AreaIndex>) -> T) -> T {
        // Nothing panics while a lock is held: the indexes stay consistent.
        let index = self.indexes[Self::at(slot)].read().unwrap_or_else(std::sync::PoisonError::into_inner);
        f(index.as_ref())
    }

    /// Runs `f` on the index of `slot` (or its absence) under a write lock.
    pub(crate) fn write<T>(&self, slot: crate::Slot, f: impl FnOnce(&mut Option<AreaIndex>) -> T) -> T {
        let mut index =
            self.indexes[Self::at(slot)].write().unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut index)
    }

    /// Takes what `cursor` recorded into the index of its slot, if one is kept and the
    /// cursor read the image `image_id` (this disc's, shared by its clones and shares);
    /// costs a test when it recorded nothing new. A cursor that read another image (of the
    /// same size and layout, so that the key cannot tell) stops recording instead: its
    /// checkpoints are that image's.
    #[inline]
    pub(crate) fn absorb(&self, cursor: &mut AreaCursor, image_id: u64) {
        let kept =
            cursor.recorder().is_none_or(|r| r.kept) && cursor.damage_recorder().is_none_or(|d| d.kept);
        if kept && cursor.has_news() {
            if cursor.image_id().is_some_and(|id| id != image_id) {
                cursor.stop_recording();
                return;
            }
            let events = self.write(cursor.slot(), |index| match index {
                Some(index) => {
                    index.absorb_drain(cursor);
                    index.take_events()
                }
                None => {
                    cursor.stop_recording();
                    Vec::new()
                }
            });
            self.push_events(cursor.slot(), events);
        }
    }

    /// Queues verdicts for [`crate::Disc::take_seek_events`].
    pub(crate) fn push_events(&self, slot: crate::Slot, events: Vec<SeekEvent>) {
        if !events.is_empty() {
            let mut queue =
                self.events[Self::at(slot)].lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            queue_events(&mut queue, events);
        }
    }

    /// Takes the queued verdicts of `slot`.
    pub(crate) fn take_events(&self, slot: crate::Slot) -> Vec<SeekEvent> {
        let mut queue = self.events[Self::at(slot)].lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *queue)
    }
}

/// The checkpoints a cursor records past an index's frontier, for [`AreaIndex::absorb`].
#[derive(Clone, Debug)]
pub(crate) struct Recorder {
    key: AreaKey,
    interval: u32,
    /// The number of the first checkpoint recorded.
    first: u32,
    /// The boundary to record next.
    next: u64,
    /// Where the cursor's scan started.
    from: u64,
    /// Bytes of frames under assembly still to store.
    budget: usize,
    checkpoints: Vec<Checkpoint>,
    stored: Stored,
    end_state: Option<EndState>,
    /// Made from the index a [`crate::Disc`] keeps, which takes the checkpoints; a cursor
    /// from a caller's index is left to the caller.
    pub(crate) kept: bool,
    /// Stopped at an unreadable sector ([`Recorder::halt`]).
    halted: bool,
}

impl Recorder {
    /// Whether anything was recorded since the last [`AreaIndex::absorb_drain`].
    pub(crate) fn has_news(&self) -> bool {
        !self.checkpoints.is_empty() || self.end_state.is_some()
    }

    /// Whether the scan's state before sector `lsn` is to be recorded.
    #[inline]
    pub(crate) fn due(&self, lsn: u64) -> bool {
        lsn == self.next
    }

    /// Records the state before sector `lsn` (a due boundary), whose bytes are `sector`.
    pub(crate) fn record(
        &mut self,
        lsn: u64,
        next_acceptable: u32,
        malformed_before: u64,
        assembling: Option<Assembling<'_>>,
        sector: &[u8; SECTOR_SIZE],
    ) {
        let at = self.first + self.checkpoints.len() as u32;
        let mut back = 0;
        if let Some(a) = assembling {
            // The frame started in an audio sector at or before this one: below 2^32.
            back = u32::try_from(lsn - a.start_lsn).unwrap_or(u32::MAX).max(1);
            if u64::from(back) > REPLAY_SECTORS {
                self.stored.add(at, a.start_lsn, (a.number, a.kind, a.remaining), a.data, self.budget);
            }
        }
        self.checkpoints.push(Checkpoint { next_acceptable, back, malformed_before, digest: digest(sector) });
        self.next += u64::from(self.interval);
    }

    /// Records the end of the scan, unless it [halted](Recorder::halt).
    pub(crate) fn finish(&mut self, next_acceptable: u32, malformed: u64) {
        if !self.halted {
            self.end_state = Some(EndState { next_acceptable, malformed });
        }
    }

    /// Records nothing more: the scan met an unreadable sector (#435), after which its
    /// state is not the image's. The checkpoints before it stay: they depend only on the
    /// sectors before them.
    pub(crate) fn halt(&mut self) {
        self.next = u64::MAX;
        self.halted = true;
    }
}

/// A fingerprint of the disc's TOC as it bears on the area of `slot` (FNV-1a, 64-bit): it
/// tells a seek index saved for one disc from one loaded for another, even of the same
/// layout, at no cost in reads. It covers the image's sector count and sector format; the
/// master TOC's version, album set size and sequence number, stored catalogue numbers,
/// genres, area pointers, disc flags and date; and the area TOC's version, maximum byte
/// rate, sample frequency code, frame format, channel count, area configuration, maximum
/// available channels, mute flags, track attribute, play time, track offset, audio
/// sector range, and each track's number, start LSN, length, start frame, duration, flags
/// and ISRC. Text is not covered.
pub(crate) fn toc_fingerprint(toc: &crate::Toc, slot: crate::Slot) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut put = |bytes: &[u8]| {
        for &b in bytes {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    };
    put(&toc.sectors.to_le_bytes());
    put(&[match toc.sector_format {
        crate::SectorFormat::Plain => 0,
        crate::SectorFormat::Raw2054 => 1,
        crate::SectorFormat::Raw2064 => 2,
    }]);
    let m = &toc.master;
    put(&[m.version.major, m.version.minor]);
    put(&m.album_set_size.to_le_bytes());
    put(&m.album_sequence_number.to_le_bytes());
    for stored in [&m.album_catalog_number_stored, &m.disc_catalog_number_stored] {
        put(&(stored.len() as u32).to_le_bytes());
        put(stored);
    }
    for g in m.album_genres.iter().chain(&m.disc_genres) {
        put(&[g.category, g.index]);
    }
    for p in [m.two_channel, m.multichannel] {
        put(&p.toc1_lsn.to_le_bytes());
        put(&p.toc2_lsn.to_le_bytes());
        put(&p.toc_sectors.to_le_bytes());
    }
    put(&[m.disc_flags]);
    put(&m.date.year.to_le_bytes());
    put(&[m.date.month, m.date.day]);
    if let Some(a) = toc.area(slot) {
        put(&[a.version.major, a.version.minor]);
        put(&a.max_byte_rate.to_le_bytes());
        put(&[
            a.sample_frequency_code,
            a.frame_format,
            a.channel_count,
            a.area_config,
            a.max_available_channels,
            a.area_mute_flags,
            a.track_attribute,
            a.playtime.minutes,
            a.playtime.seconds,
            a.playtime.frames,
            a.track_offset,
        ]);
        put(&a.audio_start_lsn.to_le_bytes());
        put(&a.audio_end_lsn.to_le_bytes());
        put(&(a.tracks.len() as u32).to_le_bytes());
        for t in &a.tracks {
            put(&[t.number, t.start_flags, t.duration_flags]);
            put(&t.start_lsn.to_le_bytes());
            put(&t.length_sectors.to_le_bytes());
            put(&t.start_frame.to_le_bytes());
            put(&t.duration_frames.to_le_bytes());
            let isrc = t.isrc.as_deref().unwrap_or("");
            put(&(isrc.len() as u32).to_le_bytes());
            put(isrc.as_bytes());
        }
    }
    h
}

/// Whether the TOC places the audio sectors of the area of `slot` past the end of the
/// image, or over the other area's TOC copies or audio sectors ([`Suspect::AreaLayout`]).
pub(crate) fn layout_suspect(toc: &crate::Toc, slot: crate::Slot) -> bool {
    let Some(a) = toc.area(slot) else { return false };
    let (s, e) = (u64::from(a.audio_start_lsn), u64::from(a.audio_end_lsn));
    if e >= toc.sectors {
        return true;
    }
    let overlaps = |from: u64, to: u64| from <= e && s <= to && from <= to;
    let other = match slot {
        crate::Slot::TwoChannel => toc.master.multichannel,
        crate::Slot::Multichannel => toc.master.two_channel,
    };
    if other.is_used() {
        let len = u64::from(other.toc_sectors);
        for t in [other.toc1_lsn, other.toc2_lsn].into_iter().filter(|&t| t != 0) {
            if overlaps(u64::from(t), u64::from(t) + len - 1) {
                return true;
            }
        }
    }
    toc.areas
        .iter()
        .filter(|o| o.slot != slot)
        .any(|o| overlaps(u64::from(o.audio_start_lsn), u64::from(o.audio_end_lsn)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(next: &[u32], end: Option<u32>) -> AreaIndex {
        AreaIndex {
            key: AreaKey::new(&crate::audio::tests_support::area(1).1, 200),
            start: 100,
            end: 200,
            interval: 10,
            inline_budget: 0,
            checkpoints: next
                .iter()
                .map(|&a| Checkpoint { next_acceptable: a, back: 0, malformed_before: 0, digest: 0 })
                .collect(),
            stored: Stored::default(),
            end_state: end.map(|a| EndState { next_acceptable: a, malformed: 0 }),
            malformed: Vec::new(),
            image_id: None,
            claims: Vec::new(),
            provisional: std::collections::BTreeMap::new(),
            events: Vec::new(),
            samples: Vec::new(),
            hint_spacing: DEFAULT_HINT_SPACING,
            max_hints: DEFAULT_MAX_HINTS,
            fingerprint: None,
            fingerprint_checked: false,
            confirmed: Vec::new(),
            damage: std::sync::Arc::default(),
        }
    }

    fn at(p: Plan<'_>) -> Option<u64> {
        match p {
            Plan::At { lsn, .. } => Some(lsn),
            Plan::Start | Plan::End(_) => None,
        }
    }

    /// `merge` past the cap (#310), with real readings in the integration tests: the oldest
    /// pending readings are settled as unverified with one event each, on the index merged
    /// into; readings already settled and a second merge add none, and the other index's queue
    /// is left alone.
    #[test]
    fn merging_past_the_cap_settles_the_oldest_once() {
        let claims =
            |n: usize| (0..n).map(|k| Claim::new(crate::Slot::TwoChannel, k as u32)).collect::<Vec<_>>();
        let (mine, theirs, settled) = (claims(MAX_CLAIMS), claims(3), claims(2));
        for c in &settled {
            assert!(c.settle(Verdict::Confirmed));
        }
        let mut a = index(&[], None);
        let mut b = index(&[], None);
        a.claims.clone_from(&mine);
        b.claims = settled.iter().chain(&theirs).cloned().collect();
        a.merge(&b).unwrap();
        assert_eq!(a.pending_claim_count(), MAX_CLAIMS);
        let events = a.take_events();
        let ids: Vec<u64> = events.iter().map(|e| e.claim).collect();
        assert_eq!(ids, mine[..3].iter().map(|c| c.id).collect::<Vec<_>>());
        assert!(events.iter().all(|e| matches!(e.speculation, Speculation::Unverified { .. })));
        assert!(theirs.iter().chain(&mine[3..]).all(|c| c.verdict().is_none()));
        a.merge(&b).unwrap();
        assert_eq!(a.pending_claim_count(), MAX_CLAIMS);
        assert!(a.take_events().is_empty(), "a second merge settles nothing");
        assert!(b.take_events().is_empty());
    }

    /// Specification 4, 4.5 item 6: a checkpoint whose straight-pass `a` is above `first`
    /// is never chosen, even when a later one has a smaller frame number in view.
    #[test]
    fn plan_takes_the_last_checkpoint_with_a_at_most_first() {
        // A huge timecode accepted between LSN 120 and 130 raises a past every later frame.
        let ix = index(&[0, 3, 9, 1_166_881, 1_166_881], None);
        assert_eq!(at(ix.plan(0)), Some(100));
        assert_eq!(at(ix.plan(2)), Some(100));
        assert_eq!(at(ix.plan(3)), Some(110));
        assert_eq!(at(ix.plan(8)), Some(110));
        assert_eq!(at(ix.plan(9)), Some(120));
        assert_eq!(at(ix.plan(1_166_880)), Some(120));
        assert_eq!(at(ix.plan(1_166_881)), Some(140));
        assert!(matches!(index(&[], None).plan(5), Plan::Start));
        let done = index(&[0, 3], Some(7));
        assert_eq!(at(done.plan(6)), Some(110));
        assert!(matches!(done.plan(7), Plan::End(EndState { next_acceptable: 7, .. })));
        assert_eq!(done.frontier(), 200);
        assert_eq!(ix.frontier(), 140);
        assert_eq!(index(&[], None).frontier(), 100);
    }

    /// A provisional start comes from one run of consecutive boundaries around `u`, never
    /// from the end of an earlier reading far before it.
    #[test]
    fn provisional_starts_stay_within_one_reading() {
        let mut ix = index(&[], None);
        let p = |seen| Provisional { back: 0, digest: 0, seen, under: None };
        // One reading over 110..130 (frames to 20), another over 160..180 (frames 50 on).
        for (lsn, seen) in [(110, 10), (120, 20), (160, 50), (170, 60)] {
            ix.provisional.insert(lsn, p(seen));
        }
        assert_eq!(ix.plan_provisional(15).map(|x| x.0), Some(110));
        // A reading that had delivered frames up to 9 only: 110 still serves frame 10.
        assert_eq!(ix.plan_provisional(10).map(|x| x.0), Some(110));
        assert_eq!(ix.plan_provisional(35), None, "between the readings");
        assert_eq!(ix.plan_provisional(55).map(|x| x.0), Some(160));
    }

    /// The LSN a cursor starts at: the area's first sector before any checkpoint, the
    /// planned checkpoint, and none past the end state.
    #[test]
    fn plan_lsn_follows_the_plan() {
        assert_eq!(index(&[], None).plan_lsn(5), Some(100));
        let done = index(&[0, 3], Some(7));
        assert_eq!(done.plan_lsn(2), Some(100));
        assert_eq!(done.plan_lsn(6), Some(110));
        assert_eq!(done.plan_lsn(7), None);
    }

    /// `memory` counts each list's capacity: the malformed sectors' among them.
    #[test]
    fn memory_counts_the_malformed_list() {
        let mut ix = index(&[], None);
        let before = ix.memory();
        ix.malformed = Vec::with_capacity(1000);
        let added = ix.malformed.capacity() * std::mem::size_of::<u32>();
        assert_eq!(ix.memory(), before + added);
    }

    /// `memory` sums every list's capacity at its element size (#465): the checkpoints,
    /// stored frames, seek hints, saved confirmations and the damage record each add
    /// exactly theirs, with the others' held too.
    #[test]
    fn memory_counts_every_list() {
        use std::mem::size_of;
        let mut ix = index(&[], None);
        let mut total = ix.memory();
        let mut grow = |ix: &mut AreaIndex, f: &dyn Fn(&mut AreaIndex) -> usize| {
            total += f(ix);
            assert_eq!(ix.memory(), total);
        };
        grow(&mut ix, &|ix| {
            ix.checkpoints = Vec::with_capacity(1000);
            ix.checkpoints.capacity() * size_of::<Checkpoint>()
        });
        grow(&mut ix, &|ix| {
            ix.stored.held = Vec::with_capacity(100);
            ix.stored.held.capacity() * size_of::<Held>()
        });
        grow(&mut ix, &|ix| {
            ix.stored.frames = vec![Frame { start: 0, bytes: Vec::with_capacity(30) }];
            ix.stored.frames.reserve_exact(6);
            ix.stored.frames.capacity() * size_of::<Frame>() + 30
        });
        grow(&mut ix, &|ix| {
            ix.samples = Vec::with_capacity(1000);
            ix.samples.capacity() * size_of::<(u32, u32)>()
        });
        grow(&mut ix, &|ix| {
            ix.confirmed = Vec::with_capacity(1000);
            ix.confirmed.capacity() * size_of::<(u32, u32, u64)>()
        });
        grow(&mut ix, &|ix| {
            let damage = damage::Damage {
                runs: Vec::with_capacity(3),
                checkpoints: Vec::with_capacity(2),
                malformed: Vec::with_capacity(5),
            };
            let added = damage.runs.capacity() * size_of::<(u64, u64)>()
                + damage.checkpoints.capacity() * size_of::<damage::DamageCheckpoint>()
                + damage.malformed.capacity() * size_of::<u32>();
            ix.damage = std::sync::Arc::new(damage);
            added
        });
    }

    #[test]
    fn options_are_checked() {
        let (_, area, _) = crate::audio::tests_support::area(4);
        for k in [0, MAX_INTERVAL + 1] {
            let e = AreaIndex::new(&area, 4, IndexOptions::new().with_interval(k)).unwrap_err();
            assert!(matches!(e, Error::InvalidArgument(_)));
        }
        let ix = AreaIndex::new(&area, 4, IndexOptions::new().with_interval(MAX_INTERVAL)).unwrap();
        assert_eq!(ix.options().interval, MAX_INTERVAL);
        assert_eq!((ix.frontier(), ix.is_complete(), ix.checkpoint_count()), (0, false, 0));
        assert!(ix.memory() >= std::mem::size_of::<AreaIndex>());
    }

    /// Knots inside the interval steer the guess; knots outside it, or out of order with
    /// its bounds, are ignored (a hostile TOC costs probes, never the interval).
    #[test]
    fn bracket_takes_the_tightest_knots_inside() {
        let knots = [(150, 10), (200, 20), (300, 30), (900, 5), (50, 1)];
        assert_eq!(bracket((100, 0), (1000, 100), &knots, 25), ((200, 20), (300, 30)));
        assert_eq!(bracket((100, 0), (1000, 100), &knots, 35), ((300, 30), (1000, 100)));
        // (900, 5) is out of order: (50, 1) lies outside; (900, 5) is the nearest frame
        // number at or below 7, and nothing after it is above 7 but the bound.
        assert_eq!(bracket((100, 0), (1000, 100), &knots, 7), ((900, 5), (1000, 100)));
        assert_eq!(bracket((100, 0), (1000, 100), &knots, 4), ((100, 0), (900, 5)));
        // Only bounds narrower than the knots.
        assert_eq!(bracket((250, 24), (280, 28), &knots, 25), ((250, 24), (280, 28)));
        assert_eq!(bracket((100, 0), (1000, 100), &[], 7), ((100, 0), (1000, 100)));
    }

    /// Thinning keeps a hint per region read and drops the closest ones first.
    #[test]
    fn hints_thin_by_gap() {
        let mut ix = index(&[], None);
        ix.add_hints(vec![(110, 10), (111, 11), (112, 12), (150, 500), (151, 508), (190, 900)]);
        ix.thin_hints(4);
        assert_eq!(ix.samples.len(), 4, "{:?}", ix.samples);
        assert!(
            ix.samples.contains(&(110, 10))
                && ix.samples.contains(&(150, 500))
                && ix.samples.contains(&(190, 900))
        );
        assert_eq!(ix.hint(505, 520, 1000).map(|h| h.0), Some(150));
        assert_eq!(ix.hint(700, 710, 1000), None, "beyond the reach");
    }

    /// Thinning a loaded index whose hints' frame numbers do not increase: a hint below the
    /// one before it counts as far from it, like the first, so the closest pair goes first.
    #[test]
    fn hints_thin_with_decreasing_frame_numbers() {
        let mut ix = index(&[], None);
        ix.samples = vec![(101, 10), (102, 5), (103, 20)];
        ix.thin_hints(2);
        assert_eq!(ix.samples, [(101, 10), (102, 5)]);
    }

    /// An area of `n` sectors where frame `t` starts at sector `at[t]`; the other sectors
    /// hold no frame record.
    fn image_at(at: &[u64], n: u64) -> Image<std::io::Cursor<Vec<u8>>> {
        let mut bytes = vec![0u8; n as usize * SECTOR_SIZE];
        for (t, &lsn) in at.iter().enumerate() {
            let t = t as u32;
            let sector = &mut bytes[lsn as usize * SECTOR_SIZE..];
            sector[0] = 1 << 2;
            sector[1..4].copy_from_slice(&[(t / 75 / 60) as u8, (t / 75 % 60) as u8, (t % 75) as u8]);
        }
        Image::options().with_format(crate::SectorFormat::Plain).open(std::io::Cursor::new(bytes)).unwrap()
    }

    /// An area of 1000 frames: frames 0 to 499 take a sector each, the others `spacing`
    /// sectors each. A search past sector 500 guided by the average density overshoots.
    fn quiet_then_loud(spacing: u64) -> (Image<std::io::Cursor<Vec<u8>>>, u64) {
        let at: Vec<u64> = (0..1000).map(|t| if t < 500 { t } else { 500 + (t - 500) * spacing }).collect();
        let n = 500 + 500 * spacing;
        (image_at(&at, n), n)
    }

    /// The cap documented on `SpeculativeOptions::max_probes`, which keeps the search within
    /// specification 7, 7.1 item 3: however many probes the options allow, a search makes at
    /// most `2 x ceil(log2(n + 1)) + 4` reads in an area of `n` sectors, even one-sector
    /// probes through stretches of sectors with no frame record (here, unbounded, the search
    /// would make 66 reads for frame 450, and up to 97 at another spacing).
    #[test]
    fn probes_stay_within_the_documented_cap() {
        let cases: &[(u64, u32)] =
            if cfg!(miri) { &[(20, 450)] } else { &[(20, 450), (20, 900), (30, 250), (30, 500)] };
        for &(spacing, first) in cases {
            let (mut image, n) = quiet_then_loud(spacing);
            let options = SpeculativeOptions::new().with_probe_sectors(1).with_max_probes(u32::MAX);
            let cap = 2 * (u64::BITS - n.leading_zeros()) + 4;
            let mut calls = 0;
            let found =
                locate(&mut image, (0, n), (first, 1000), &[(0, 0)], &options, &mut |_| calls += 1).unwrap();
            assert!(
                found.reads <= cap && calls <= cap,
                "spacing {spacing}, frame {first}: {found:?}, cap {cap}"
            );
        }
    }

    /// Probes of 1 and 2 sectors, fewer than half a probe plus [`ILLINOIS_MARGIN`], through
    /// regula falsi: its guess backs off by that much without underflowing.
    #[test]
    fn small_probes_through_regula_falsi() {
        let (mut image, n) = quiet_then_loud(8);
        let firsts: &[u32] = if cfg!(miri) { &[450] } else { &[150, 250, 450, 500] };
        for per in [1, 2] {
            let options = SpeculativeOptions::new().with_probe_sectors(per);
            for &first in firsts {
                let found =
                    locate(&mut image, (0, n), (first, 1000), &[(0, 0)], &options, &mut |_| ()).unwrap();
                assert!(found.lsn > 0 && found.frame < first, "{per}, frame {first}: {found:?}");
            }
        }
    }

    /// An area of `frames` frames whose frame `t` starts at sector `t * spacing` and whose
    /// other sectors hold no frame record.
    fn sparse_image(frames: u32, spacing: u64) -> Image<std::io::Cursor<Vec<u8>>> {
        let at: Vec<u64> = (0..u64::from(frames)).map(|t| t * spacing).collect();
        image_at(&at, u64::from(frames) * spacing)
    }

    /// One-sector and two-sector probes through sectors with no frame record: the read that
    /// holds the sector found is handed on, so that it is not read again.
    #[test]
    fn the_read_holding_the_sector_found_is_handed_on() {
        let mut image = sparse_image(60, 3);
        let firsts: &[u32] = if cfg!(miri) { &[41] } else { &[13, 29, 41, 55] };
        for per in [1, 2] {
            let options = SpeculativeOptions::new().with_probe_sectors(per);
            for &first in firsts {
                let found =
                    locate(&mut image, (0, 180), (first, 60), &[(0, 0)], &options, &mut |_| ()).unwrap();
                assert!(found.lsn > 0 && found.frame < first, "{per}, frame {first}: {found:?}");
                let (at, bytes, _) = found.chunk.as_ref().expect("the read that holds lsn");
                assert!((*at..*at + (bytes.len() / SECTOR_SIZE) as u64).contains(&found.lsn));
            }
        }
    }

    /// Issue #434: where the bit rate rises, a read back from the first probe sized at the
    /// area's average density can begin just past the frame before the one wanted and find
    /// no sector below it. The search goes on below that read instead of giving up (which
    /// made a cursor scan the area from its first sector). Every frame of an area whose
    /// frames take 1 sector, then 4 to 6, gets a sector whose first record is below it.
    #[test]
    fn search_goes_on_below_a_read_that_missed() {
        // Frame sizes in sectors: 600 quiet frames, then 300 loud ones of uneven size.
        let sizes: Vec<u64> =
            (0..900u64).map(|t| if t < 600 { 1 } else { 4 + (t * 7 + t / 5) % 3 }).collect();
        let n: u64 = sizes.iter().sum();
        let mut bytes = vec![0u8; n as usize * SECTOR_SIZE];
        let mut lsn = 0;
        for (t, &size) in sizes.iter().enumerate() {
            let t = t as u32;
            let sector = &mut bytes[lsn as usize * SECTOR_SIZE..];
            // One frame record (4.3.2): a frame starts here, no packet records before it.
            sector[0] = 1 << 2;
            sector[1..4].copy_from_slice(&[(t / 75 / 60) as u8, (t / 75 % 60) as u8, (t % 75) as u8]);
            lsn += size;
        }
        let mut image = Image::options()
            .with_format(crate::SectorFormat::Plain)
            .open(std::io::Cursor::new(bytes))
            .unwrap();
        let options = SpeculativeOptions::new();
        // Under Miri, two frames: 858, where the read back fell short, and one in the quiet
        // part. Near the area's start the search stops with an interval too short to probe.
        let frames: Vec<u32> = if cfg!(miri) { vec![300, 858] } else { (50..900).collect() };
        for first in frames {
            let mut sectors = 0;
            let found =
                locate(&mut image, (0, n), (first, 900), &[(0, 0)], &options, &mut |c| sectors += c).unwrap();
            assert!(found.lsn > 0, "frame {first}: nothing found ({} reads)", found.reads);
            assert!(found.frame < first && found.reads <= options.max_probes, "frame {first}: {found:?}");
            assert!(sectors <= u64::from(found.reads) * LAST_READ_BUDGET, "frame {first}: {sectors} sectors");
        }
    }

    /// A sector's first frame record, as a frame number: its timecode's minutes, seconds
    /// and frames (specification 4, 4.3.2); none for a sector of no frame record.
    #[test]
    fn first_record_counts_minutes() {
        // One frame record, no packet: the timecode follows the header.
        let mut sector = [(1 << 2), 2, 3, 4];
        assert_eq!(first_record(&sector), Some((2 * 60 + 3) * 75 + 4));
        sector[0] = 0;
        assert_eq!(first_record(&sector), None);
    }

    /// Indexes of other checkpoints are not equal, the rest of their state the same.
    #[test]
    fn indexes_of_other_checkpoints_differ() {
        assert_eq!(index(&[0, 3], None), index(&[0, 3], None));
        assert_ne!(index(&[0, 3], None), index(&[0, 4], None));
        assert_ne!(index(&[0], None), index(&[0, 3], None));
    }

    /// A confirmation of a sector kept again with its digest keeps the smallest `u`; with
    /// another digest (the sector read otherwise), it replaces the one held.
    #[test]
    fn a_confirmation_of_another_digest_replaces_the_one_held() {
        let mut ix = index(&[], None);
        ix.fingerprint_checked = true;
        ix.keep_confirmation(150, 8, 1);
        ix.keep_confirmation(150, 10, 1);
        assert_eq!(ix.confirmation(150, 9), Some(1));
        ix.keep_confirmation(150, 12, 2);
        assert_eq!(ix.confirmation(150, 12), Some(2));
        assert_eq!(ix.confirmation(150, 11), None);
        assert_eq!(ix.confirmation_count(), 1);
    }

    /// Thinning hints that begin at frame 0: the gaps are differences of frame numbers, the
    /// closest pair's later hint goes first.
    #[test]
    fn hints_thin_from_frame_zero() {
        let mut ix = index(&[], None);
        ix.samples = vec![(101, 0), (102, 10), (103, 11), (104, 30)];
        ix.thin_hints(3);
        assert_eq!(ix.samples, [(101, 0), (102, 10), (104, 30)]);
    }

    #[test]
    fn digest_is_fnv1a() {
        // FNV-1a of 2048 zero bytes, computed independently.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for _ in 0..SECTOR_SIZE {
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        assert_eq!(digest(&[0; SECTOR_SIZE]), h);
        assert_ne!(digest(&[0; SECTOR_SIZE]), digest(&[1; SECTOR_SIZE]));
    }

    /// Frames under assembly within the budget: a frame of another start sector gets a
    /// buffer of its own, a new frame or the growth of the last one that would pass the
    /// budget is not stored, and one that fits it exactly is.
    #[test]
    fn stored_frames_keep_within_the_budget() {
        let mut s = Stored::default();
        assert!(!s.add(0, 10, (1, FrameKind::Dst, 0), &[1; 8], 6), "a first frame past the budget");
        assert!(s.add(0, 10, (1, FrameKind::Dst, 0), &[1; 4], 6));
        assert!(!s.add(1, 10, (1, FrameKind::Dst, 0), &[1; 8], 6), "its growth past the budget");
        assert!(s.add(1, 10, (1, FrameKind::Dst, 0), &[1; 6], 6), "its growth to the budget");
        assert!(s.add(2, 20, (2, FrameKind::Dst, 0), &[2; 3], 9), "another frame");
        assert_eq!((s.frames.len(), s.used), (2, 9));
        assert_eq!(s.get(2).map(|(h, b)| (h.number, b.to_vec())), Some((2, vec![2; 3])));
    }

    /// At most `max_hints` confirmations are kept; past it, the lowest sector goes first.
    #[test]
    fn confirmations_are_capped_at_max_hints() {
        let mut ix = index(&[], None);
        (ix.fingerprint_checked, ix.max_hints) = (true, 2);
        for lsn in [150, 160, 170] {
            ix.keep_confirmation(lsn, 0, lsn);
        }
        assert_eq!(ix.confirmation_count(), 2);
        assert_eq!(ix.confirmation(150, 0), None);
        assert_eq!((ix.confirmation(160, 0), ix.confirmation(170, 0)), (Some(160), Some(170)));
    }

    /// A hint spacing or a maximum of 0 records no hints: a cursor gets no recorder.
    #[test]
    fn no_hint_recorder_without_spacing_or_room() {
        let mut ix = index(&[], None);
        assert!(ix.hint_recorder().is_some());
        ix.hint_spacing = 0;
        assert!(ix.hint_recorder().is_none());
        (ix.hint_spacing, ix.max_hints) = (DEFAULT_HINT_SPACING, 0);
        assert!(ix.hint_recorder().is_none());
    }

    /// Hints are thinned only past `max_hints`, then to three quarters of it.
    #[test]
    fn hints_thin_past_max_hints_to_three_quarters() {
        let mut ix = index(&[], None);
        ix.max_hints = 4;
        ix.add_hints(vec![(110, 10), (120, 20), (130, 30), (140, 40)]);
        assert_eq!(ix.hint_count(), 4);
        ix.add_hints(vec![(150, 50)]);
        assert_eq!(ix.hint_count(), 3);
        let mut ix = index(&[], None);
        ix.max_hints = 2;
        ix.add_hints(vec![(110, 10), (120, 20), (130, 30)]);
        assert_eq!(ix.hint_count(), 2);
    }

    /// Pruning drops the provisional checkpoints the exact ones reach, and keeps those past
    /// the frontier.
    #[test]
    fn pruning_keeps_provisional_checkpoints_past_the_frontier() {
        let mut ix = index(&[0, 3], None);
        let p = Provisional { back: 0, digest: 0, seen: 0, under: None };
        for lsn in [100, 110, 120, 130] {
            ix.provisional.insert(lsn, p);
        }
        assert_eq!(ix.frontier(), 110);
        ix.prune_provisional();
        assert_eq!(ix.provisional.keys().copied().collect::<Vec<_>>(), [120, 130]);
    }

    /// `queue_events` keeps the last [`MAX_EVENTS`], whether the events come in one batch
    /// longer than the cap or a few at a time onto a full queue.
    #[test]
    fn queued_events_keep_the_last_max_events() {
        let event = |claim| SeekEvent {
            slot: crate::Slot::TwoChannel,
            claim,
            speculation: Speculation::Unverified { lsn: 1, first: 0 },
        };
        let mut queue = Vec::new();
        queue_events(&mut queue, (0..MAX_EVENTS as u64 + 5).map(event));
        assert_eq!(queue.len(), MAX_EVENTS);
        assert_eq!((queue[0].claim, queue[MAX_EVENTS - 1].claim), (5, MAX_EVENTS as u64 + 4));
        let next = MAX_EVENTS as u64 + 5;
        queue_events(&mut queue, (next..next + 5).map(event));
        assert_eq!(queue.len(), MAX_EVENTS);
        assert_eq!((queue[0].claim, queue[MAX_EVENTS - 1].claim), (10, next + 4));
    }

    /// The end of the read `hint` gives for a range it holds no later sample for (`false`):
    /// from the last sample of the hint's run below `end`, the range's remaining frames at the
    /// larger of the local density and the area's average, plus a quarter and 4 sectors. The
    /// local density is the run's when it spans 3 frames or more, else that between the
    /// previous sample and the hint when the previous sample is below it in sector and frame.
    #[test]
    fn hint_reads_at_the_larger_density() {
        // The index's area is sectors 100 to 200: over 100 frames, 1 sector per frame.
        let hint = |samples: &[(u32, u32)], first, end, playtime| {
            let mut ix = index(&[], None);
            ix.samples = samples.to_vec();
            ix.hint(first, end, playtime)
        };
        let read = |from: u64, frames: u64, s: u64, f: u64| {
            let span = frames * s / f;
            from + span + span / 4 + 4
        };
        // A run of 3 frames, 10 sectors each: from its end at that density.
        assert_eq!(hint(&[(110, 10), (140, 13)], 11, 40, 100), Some((110, 10, read(140, 27, 30, 3), false)));
        // A run of 2 frames: too short, the average density from its end.
        assert_eq!(hint(&[(110, 10), (130, 12)], 11, 40, 100), Some((110, 10, read(130, 28, 1, 1), false)));
        // The previous sample, 8 frames and 90 sectors before the hint: denser than average.
        assert_eq!(hint(&[(100, 2), (190, 10)], 15, 40, 100), Some((190, 10, read(190, 30, 90, 8), false)));
        // A previous sample of the same frame number gives no density: the average.
        assert_eq!(hint(&[(100, 10), (110, 10)], 20, 40, 100), Some((110, 10, read(110, 30, 1, 1), false)));
        // Over 10 frames, the average is 10 sectors per frame; the previous sample's 40 sectors
        // over 8 frames are sparser.
        assert_eq!(hint(&[(150, 2), (190, 10)], 15, 40, 10), Some((190, 10, read(190, 30, 10, 1), false)));
    }

    /// The search on an area whose bit rate rises 8-fold at frame 500, pinned: for each
    /// frame wanted and search interval, the sector found, its frame and the sizes of the
    /// reads. In the quiet part the probes close in from below, the 5th read reads what is
    /// left of [`LAST_READ_BUDGET`] (#123) and regula falsi then reads back through its upper
    /// bound; in the loud part the second probe follows the first's local density. Intervals
    /// that begin past sector 0 (a hint or a checkpoint below the frame) search from there.
    #[test]
    fn search_reads_are_pinned_where_the_bit_rate_rises() {
        type Case = (u64, u32, u32, u64, u32, &'static [u64]);
        // (interval start, its frame number, frame wanted, sector found, its frame, reads).
        const CASES: &[Case] = &[
            (0, 0, 100, 99, 99, &[8, 8]),
            (0, 0, 300, 266, 266, &[8, 8, 8, 8, 48]),
            (0, 0, 425, 423, 423, &[8, 8, 8, 8, 48, 8, 8]),
            (0, 0, 475, 474, 474, &[8, 8, 8, 8, 48, 8, 8, 8]),
            (0, 0, 525, 692, 524, &[8, 8, 8]),
            (0, 0, 975, 4292, 974, &[8, 8, 50]),
            (100, 100, 450, 433, 433, &[8, 8, 8, 8, 48, 8, 8]),
            (520, 502, 600, 1292, 599, &[8, 8, 8, 32]),
            (1000, 562, 800, 2884, 798, &[8, 8, 8, 8]),
        ];
        let (mut image, n) = quiet_then_loud(8);
        let options = SpeculativeOptions::new();
        for &(lo, lo_t, first, lsn, frame, reads) in CASES {
            let mut sizes = Vec::new();
            let found =
                locate(&mut image, (lo, n), (first, 1000), &[(lo, lo_t)], &options, &mut |c| sizes.push(c))
                    .unwrap();
            assert_eq!((found.lsn, found.frame, &sizes[..]), (lsn, frame, reads), "from {lo}, frame {first}");
            assert_eq!((found.reads as usize, found.used), (reads.len(), reads.iter().sum()));
        }
    }

    /// With probes of 1 or 2 sectors through sectors of no frame record, the search stops
    /// only once the sector found is within [`CLOSE_SECTORS`] and a probe of frame `first`.
    #[test]
    fn sparse_search_ends_close_before_the_frame() {
        let mut image = sparse_image(60, 3);
        for per in [1, 2] {
            let options = SpeculativeOptions::new().with_probe_sectors(per);
            let found = locate(&mut image, (0, 180), (41, 60), &[(0, 0)], &options, &mut |_| ()).unwrap();
            assert!(
                found.frame < 41 && 3 * 41 - found.lsn <= CLOSE_SECTORS + u64::from(per),
                "{per}: {found:?}"
            );
        }
    }

    /// An interval that begins between two frames' sectors (as from a checkpoint), where the
    /// frames take 60 sectors each and the area's average is lower: the read back from the
    /// first probe's upper bound begins below the interval's start and finds no sector below
    /// the frame wanted. With no sector left to search before it, the search ends there, at
    /// the interval's start with nothing found, instead of going on below the interval.
    #[test]
    fn a_read_back_below_the_interval_start_ends_the_search() {
        // Frames 0 to 9 take 60 sectors each, the others 40.
        const FRAMES: u64 = 60;
        let at: Vec<u64> = (0..FRAMES).map(|t| if t < 10 { t * 60 } else { 600 + (t - 10) * 40 }).collect();
        let n = at[at.len() - 1] + 40;
        let mut image = image_at(&at, n);
        // From sector 200, between frame 3 (sector 180) and frame 4 (sector 240), for frame 4.
        let options = SpeculativeOptions::new().with_probe_sectors(2);
        let mut sizes = Vec::new();
        let found =
            locate(&mut image, (200, n), (4, FRAMES as u32), &[(200, 3)], &options, &mut |c| sizes.push(c))
                .unwrap();
        assert_eq!((found.lsn, found.frame, found.chunk.is_none()), (200, 0, true), "{found:?}");
        assert_eq!(sizes, [2, 2, 50]);
    }
}

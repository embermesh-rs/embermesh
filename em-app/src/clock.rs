//! Retained wall-clock codec, keeper and sink. Pure; the retained RAM itself
//! lives in `fw-nrf` and `fw-esp`.

use core::sync::atomic::{AtomicU32, Ordering};

use embermesh::clock::{RtcSink, WallClock};
use embermesh::gps::GpsLink;
use embermesh::role::Role;
use meshcore::time::{MillisClock, RtcClock, TimeSource};

/// Magic word of the retained block.
const MAGIC: u32 = 0xAA55_CC33;
/// Magic word of a retained block whose time came from GPS on an unset clock and is not vouched
/// for yet (`embermesh::gps::guard::GpsGuard::is_time_vouched`). Images that do not know it
/// reject the block, so they boot with the clock unset rather than trust that time.
const MAGIC_UNVOUCHED: u32 = 0x5AA5_33CC;

/// Earliest time accepted from the retained block (Unix seconds, 2026-03-01).
pub const MIN_VALID_TIME: u32 = 1_772_323_200;

/// How far past the build epoch a retained time may lie and still be believed: 20 years of
/// 365 days. A block encoded from uninitialised RAM (seen once as 16 Jan 2091) is well formed, so
/// only a bound on the value can reject it.
pub const MAX_AHEAD_SECS: u32 = 20 * 365 * 86_400;

/// The latest time believed for firmware built at `build_epoch` ([`MAX_AHEAD_SECS`] later).
pub const fn max_valid(build_epoch: u32) -> u32 {
    build_epoch.saturating_add(MAX_AHEAD_SECS)
}

/// Whether `t` may be kept in the retained block: after [`MIN_VALID_TIME`] and not past
/// [`max_valid`]`(build_epoch)`.
pub const fn is_storable(t: u32, build_epoch: u32) -> bool {
    t > MIN_VALID_TIME && t <= max_valid(build_epoch)
}

/// The retained block for time `t`: `[MAGIC, t, MAGIC.rotate_left(7) ^ !t]`.
pub const fn encode(t: u32) -> [u32; 3] {
    encode_vouched(t, true)
}

/// The retained block for time `t`, marked as not vouched for unless `vouched`: the magic is
/// then [`MAGIC_UNVOUCHED`].
pub const fn encode_vouched(t: u32, vouched: bool) -> [u32; 3] {
    let magic = if vouched { MAGIC } else { MAGIC_UNVOUCHED };
    [magic, t, magic.rotate_left(7) ^ !t]
}

/// The retained block for time `t` with the GPS guard's state now ([`crate::gps::time_unvouched`]):
/// what the platform stores.
pub fn encode_now(t: u32) -> [u32; 3] {
    encode_vouched(t, !crate::gps::time_unvouched())
}

/// The time held by a retained block, if the block is intact and the time is plausible
/// (`t > MIN_VALID_TIME`).
pub const fn decode(words: [u32; 3]) -> Option<u32> {
    match decode_vouched(words) {
        Some((t, _)) => Some(t),
        None => None,
    }
}

/// [`decode`], and whether the time is vouched for. A block written by an image that did not
/// mark it (every block has [`MAGIC`] there) counts as vouched for, as that image treated it.
pub const fn decode_vouched(words: [u32; 3]) -> Option<(u32, bool)> {
    let t = words[1];
    let vouched = words[0] == MAGIC;
    if (vouched || words[0] == MAGIC_UNVOUCHED)
        && words[2] == words[0].rotate_left(7) ^ !t
        && t > MIN_VALID_TIME
    {
        Some((t, vouched))
    } else {
        None
    }
}

/// Restores the wall clock from a retained block read at boot: if the block is intact and
/// plausible, the clock is set to it as [`TimeSource::ClockReboot`] (allowed to step) and the
/// time is returned. A damaged or implausible block leaves the clock alone.
pub fn restore<M: MillisClock, S: RtcSink>(
    wall: &mut WallClock<M, S>,
    words: [u32; 3],
) -> Option<u32> {
    let t = decode(words)?;
    // `ClockReboot` may step in either direction, so the set cannot be refused.
    wall.set(t, TimeSource::ClockReboot).ok()?;
    Some(t)
}

/// The largest lead the retained word holds, in seconds (about 194 days; a longer one is cut,
/// which ends the resumed slew early).
const LEAD_MAX: u32 = 0x00FF_FFFF;

/// The check byte of a lead stored with the time `shown`.
const fn lead_check(shown: u32, lead: u32) -> u8 {
    let h = shown ^ lead.wrapping_mul(0x9E37_79B1);
    (h ^ (h >> 8) ^ (h >> 16) ^ (h >> 24)) as u8 ^ 0x5A
}

/// The retained word that carries the part of a slew still to run: the lead in whole seconds
/// (24 bits, see [`LEAD_MAX`]) over a check byte that binds it to the time `shown` stored with
/// it. The platform clears the word whenever it stores a time on its own (a step), so a stale
/// lead is not applied to another time; the check byte guards the rest. Images that do not know
/// the word ignore it.
pub const fn encode_lead(shown: u32, lead_secs: u32) -> u32 {
    let lead = if lead_secs > LEAD_MAX {
        LEAD_MAX
    } else {
        lead_secs
    };
    lead << 8 | lead_check(shown, lead) as u32
}

/// The lead (whole seconds, never 0) held by `word` for the clock block's time `shown`, if the
/// check byte matches.
pub const fn decode_lead(word: u32, shown: u32) -> Option<u32> {
    let lead = word >> 8;
    if lead != 0 && word & 0xFF == lead_check(shown, lead) as u32 {
        Some(lead)
    } else {
        None
    }
}

/// The slew lead to keep with `est`, an estimate of the time shown made `est - last_secs` seconds
/// after `last_secs` was stored with a lead of `last_lead` (for the panic and halt paths, which
/// store the estimate without the wall clock). The estimate runs at full speed while a slew
/// removes 1 s in 12 from the shown time, so the true time (shown less lead) moves with it and
/// the lead is unchanged, unless the slew would have ended by then: 0. An estimate before
/// `last_secs` keeps no lead either.
pub const fn lead_after(last_secs: u32, last_lead: u32, est: u32) -> u32 {
    if est < last_secs || (est - last_secs) / 12 >= last_lead {
        0
    } else {
        last_lead
    }
}

/// What [`restore_slew`] restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Restored {
    /// The time the clock showed before the reset (it shows it again now).
    pub shown: u32,
    /// The time the clock is slewing back to, if the reset interrupted a slew: `shown` less the
    /// lead that was left. The true time as the last trusted set gave it.
    pub target: Option<u32>,
    /// The time is vouched for (see [`decode_vouched`]). One that is not must not anchor the
    /// role's replay floor or what it signs ([`trust_restored`]).
    pub vouched: bool,
}

/// [`restore`], and resumes a slew the reset interrupted. The clock is stepped to the time shown
/// (never to the earlier target, which would repeat seconds already sent) and then set to the
/// target, which slews. The lead is believed only if its check word matches the shown time and
/// the target is not before `build_epoch` (a slew never aims earlier than the build day).
pub fn restore_slew<M: MillisClock, S: RtcSink>(
    wall: &mut WallClock<M, S>,
    words: [u32; 3],
    lead_word: u32,
    build_epoch: u32,
) -> Option<Restored> {
    let vouched = decode_vouched(words)?.1;
    // Before the clock is set: setting it rewrites the retained block (`encode_now`), which must
    // keep the mark, or a reset before `trust_restored` would trust the time.
    crate::gps::set_restored_unvouched(!vouched);
    let shown = restore(wall, words)?;
    let target = decode_lead(lead_word, shown)
        .and_then(|lead| shown.checked_sub(lead))
        .filter(|&t| t >= build_epoch && t >= MIN_VALID_TIME);
    if let Some(t) = target {
        // A set below the time shown slews; it cannot be refused. It is a `Manual` set, which
        // the sink takes as a set by hand that vouches for the time: put the mark back (a slew
        // writes no block, so none was written without it).
        wall.set(t, TimeSource::Manual).ok()?;
        crate::gps::set_restored_unvouched(!vouched);
    }
    Some(Restored {
        shown,
        target,
        vouched,
    })
}

/// Hands a clock restored from the retained block to the role (`shown`: the wall clock now, at
/// `now_ms`): a vouched-for time anchors its replay floor and what it signs
/// ([`Role::trust_clock`], [`Role::trust_clock_slewing`] while a slew resumes). One that is not
/// anchors nothing: the board's GPS guard (`gps`) is told the clock holds an unvouched time
/// again, so the roles keep holding their automatic adverts and the time waits to be vouched
/// for, as before the reset. Without a guard (no GPS, or a KISS image) the retained clock keeps
/// it marked until the clock is set by hand. Returns whether the role trusted it.
pub fn trust_restored<R: Role>(
    role: &mut R,
    gps: Option<&dyn GpsLink>,
    r: Restored,
    shown: u32,
    now_ms: u32,
) -> bool {
    if !r.vouched {
        match gps {
            Some(g) => crate::gps::hand_restored_to_guard(g),
            None => crate::gps::set_restored_unvouched(true),
        }
        return false;
    }
    match r.target {
        // Slewing: the time shown is ahead of the true time by the lead left.
        Some(target) => role.trust_clock_slewing(shown, target, now_ms),
        None => role.trust_clock(shown, now_ms),
    }
    true
}

/// Raises a valid retained block's time to at least `floor` (the build epoch); a time past
/// [`max_valid`]`(floor)` is rejected (all-zero words, which [`decode`] refuses); an invalid
/// block is returned unchanged, so [`restore`] still rejects it.
pub fn clamp_restored(words: [u32; 3], floor: u32) -> [u32; 3] {
    match decode_vouched(words) {
        Some((t, _)) if t > max_valid(floor) => [0; 3],
        Some((t, vouched)) if t < floor => encode_vouched(floor, vouched),
        _ => words,
    }
}

/// What a platform writes to the clock words and the slew-lead word of its retained block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kept {
    /// The three clock words ([`encode_now`], or zeros, which [`decode`] refuses).
    pub clock: [u32; 3],
    /// The slew-lead word ([`encode_lead`], or zero for no lead).
    pub lead: u32,
}

/// The time last kept in the retained block in this run, with the uptime and slew lead then: what
/// the panic handler, the halts and a reboot estimate the current time from. Each method says what
/// to write to the block; the platform writes it.
#[derive(Debug, Default)]
pub struct Keeper {
    /// Unix seconds, 0 for none.
    secs: AtomicU32,
    /// The wrapping millisecond clock when `secs` was stored.
    at_ms: AtomicU32,
    /// The slew lead stored with `secs` (0 for none).
    lead: AtomicU32,
}

impl Keeper {
    /// Nothing kept yet.
    pub const fn new() -> Self {
        Self {
            secs: AtomicU32::new(0),
            at_ms: AtomicU32::new(0),
            lead: AtomicU32::new(0),
        }
    }

    /// Keeps `t` (Unix seconds) at uptime `now_ms`. A time outside [`is_storable`] is refused
    /// (`None`), and what was kept before stays: an unset clock must not overwrite a good time.
    pub fn store(&self, t: u32, now_ms: u32, build_epoch: u32) -> Option<Kept> {
        if !is_storable(t, build_epoch) {
            return None;
        }
        self.lead.store(0, Ordering::Relaxed);
        self.at_ms.store(now_ms, Ordering::Relaxed);
        self.secs.store(t, Ordering::Relaxed);
        // A time stored on its own (a step) ends any slew the lead word described.
        Some(Kept {
            clock: encode_now(t),
            lead: 0,
        })
    }

    /// An explicit set of the clock to `t`: [`Keeper::store`], but a time not after
    /// [`MIN_VALID_TIME`] (`clkreboot`'s) discards the one kept before, so the next boot starts
    /// with the clock unset rather than at the old time (as ZephCore, which replaces its backup on
    /// such a set). A time too far ahead is only refused.
    pub fn set(&self, t: u32, now_ms: u32, build_epoch: u32) -> Option<Kept> {
        if t > MIN_VALID_TIME {
            return self.store(t, now_ms, build_epoch);
        }
        self.secs.store(0, Ordering::Relaxed);
        self.lead.store(0, Ordering::Relaxed);
        Some(Kept {
            clock: [0; 3],
            lead: 0,
        })
    }

    /// Keeps the part of a slew still to run (`lead_secs`, 0 for none) with the time `shown` that
    /// was stored with it, and returns the slew-lead word.
    pub fn store_lead(&self, shown: u32, lead_secs: u32) -> u32 {
        self.lead.store(lead_secs, Ordering::Relaxed);
        encode_lead(shown, lead_secs)
    }

    /// The best estimate of the time at `now_ms`: the last kept time plus the whole seconds of
    /// uptime since. `None` if nothing is kept, or the estimate is not [`is_storable`] (whatever
    /// the memory held, an implausible time is never encoded).
    pub fn estimate(&self, now_ms: u32, build_epoch: u32) -> Option<Kept> {
        let last = self.secs.load(Ordering::Relaxed);
        if last == 0 {
            return None;
        }
        let elapsed_ms = now_ms.wrapping_sub(self.at_ms.load(Ordering::Relaxed));
        let est = last.saturating_add(elapsed_ms / 1000);
        if !is_storable(est, build_epoch) {
            return None;
        }
        // The lead word is bound to the time it was stored with: re-bind it to the estimate.
        let lead = lead_after(last, self.lead.load(Ordering::Relaxed), est);
        Some(Kept {
            clock: encode_now(est),
            lead: encode_lead(est, lead),
        })
    }
}

/// An [`RtcSink`] that hands every accepted clock set to a store function (the retained RAM).
#[derive(Clone, Copy, Debug)]
pub struct RetainedSink {
    /// Stores `t` (Unix seconds) in retained memory, or discards what is there if `t` is too early
    /// to be kept ([`Keeper::set`]).
    pub store: fn(u32),
}

impl RtcSink for RetainedSink {
    fn write(&mut self, t: u32) {
        (self.store)(t);
    }
    fn note_source(&mut self, src: TimeSource) {
        crate::gps::note_clock_source(src);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use embermesh::gps::guard::GpsGuard;

    /// A role that records what it was told to trust.
    #[derive(Default)]
    pub(crate) struct TrustLog {
        pub(crate) trusted: Option<(u32, Option<u32>)>,
    }

    impl Role for TrustLog {
        fn on_event(
            &mut self,
            _ev: embermesh::role::MeshEvent,
            _sys: &mut embermesh::role::Sys<'_>,
        ) -> embermesh::effects::Effects {
            embermesh::effects::Effects::NONE
        }
        fn next_deadline(&self, _now_ms: u32) -> Option<u32> {
            None
        }
        fn trust_clock(&mut self, rtc_now: u32, _now_ms: u32) {
            self.trusted = Some((rtc_now, None));
        }
        fn trust_clock_slewing(&mut self, shown: u32, target: u32, _now_ms: u32) {
            self.trusted = Some((shown, Some(target)));
        }
    }

    #[test]
    fn a_block_says_whether_its_time_is_vouched_for() {
        let t = 1_800_000_000;
        assert_eq!(decode_vouched(encode_vouched(t, false)), Some((t, false)));
        assert_eq!(decode(encode_vouched(t, false)), Some(t));
        // A block from an image that did not mark it counts as vouched for.
        assert_eq!(decode_vouched(encode(t)), Some((t, true)));
        // Each magic has its own check word: a swapped magic is no block.
        let mut w = encode_vouched(t, false);
        w[0] = encode(t)[0];
        assert_eq!(decode_vouched(w), None);
        // Raised to the build: the mark is kept.
        let build = 1_810_000_000;
        assert_eq!(
            decode_vouched(clamp_restored(encode_vouched(t, false), build)),
            Some((build, false))
        );
    }

    #[test]
    fn only_a_vouched_for_restored_time_is_trusted() {
        // `restore_slew` records the block's mark in the GPS statics.
        let _statics = crate::lock_statics();
        let t = 1_800_000_000;
        let ms = core::cell::Cell::new(0);
        let kept = core::cell::Cell::new(0);
        // A vouched-for block: the role anchors to it, and to the target of a resumed slew.
        let mut wall = WallClock::with_sink(Ms2(&ms), Keep(&kept), 0);
        let r = restore_slew(&mut wall, encode(t), 0, 1_790_000_000).expect("restored");
        assert!(r.vouched);
        let mut role = TrustLog::default();
        assert!(trust_restored(&mut role, None, r, t, 0));
        assert_eq!(role.trusted, Some((t, None)));
        let mut wall = WallClock::with_sink(Ms2(&ms), Keep(&kept), 0);
        let lead = encode_lead(t, 600);
        let r = restore_slew(&mut wall, encode(t), lead, 1_790_000_000).expect("restored");
        let mut role = TrustLog::default();
        assert!(trust_restored(&mut role, None, r, t, 0));
        assert_eq!(role.trusted, Some((t, Some(t - 600))));
        // One that is not still sets the clock, and says so (the GPS side of `trust_restored`
        // is tested with the GPS statics, in `gps`).
        let mut wall = WallClock::with_sink(Ms2(&ms), Keep(&kept), 0);
        let r =
            restore_slew(&mut wall, encode_vouched(t, false), 0, 1_790_000_000).expect("restored");
        assert_eq!((r.shown, r.vouched), (t, false));
        assert_eq!(wall.now(), t);
        crate::gps::set_restored_unvouched(false);
    }

    /// The retained block of the boot tests below, written as the firmware's store does.
    static BLOCK: std::sync::Mutex<[u32; 3]> = std::sync::Mutex::new([0; 3]);

    fn store_block(t: u32) {
        *BLOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = encode_now(t);
    }

    fn block() -> Option<(u32, bool)> {
        decode_vouched(
            *BLOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// A boot's wall clock over the firmware's retained sink, after a power cycle (no guard
    /// state, no restored mark).
    fn boot_clock(ms: &core::cell::Cell<u32>) -> WallClock<Ms2<'_>, RetainedSink> {
        crate::gps::GpsHandle.with_guard(&mut GpsGuard::clock_set_manually);
        crate::gps::set_restored_unvouched(false);
        *BLOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = [0; 3];
        WallClock::with_sink(Ms2(ms), RetainedSink { store: store_block }, 0)
    }

    /// The block `restore` rewrites while it sets the clock keeps an unvouched mark, before
    /// `trust_restored` runs, so a reset in between (a watchdog, a brownout, a failed role boot)
    /// still does not trust the time. With a resumed slew too.
    #[test]
    fn restoring_an_unvouched_block_rewrites_it_unvouched() {
        let _statics = crate::lock_statics();
        let t = 1_800_000_000;
        let ms = core::cell::Cell::new(0);
        for lead in [0, encode_lead(t, 600)] {
            let mut wall = boot_clock(&ms);
            let r = restore_slew(&mut wall, encode_vouched(t, false), lead, 1_790_000_000)
                .expect("restored");
            assert!(!r.vouched);
            assert_eq!(block(), Some((t, false)), "lead word {lead:#x}");
            // The boot code renews the guard's copy from a guard that does not know the restored
            // state yet (the GPS boot prefs): the mark holds.
            assert!(crate::gps::GpsHandle.time_vouched());
            store_block(t + 1);
            assert_eq!(block(), Some((t + 1, false)));
        }
        crate::gps::set_restored_unvouched(false);
    }

    /// Without a guard (no GPS, a KISS image) the restored time stays unvouched: the role is
    /// not told to trust it and the block keeps the mark, through other sources' sets, until the
    /// clock is set by hand.
    #[test]
    fn an_unvouched_restored_time_without_a_guard_waits_for_a_set_by_hand() {
        let _statics = crate::lock_statics();
        let t = 1_800_000_000;
        let ms = core::cell::Cell::new(0);
        let mut wall = boot_clock(&ms);
        let r =
            restore_slew(&mut wall, encode_vouched(t, false), 0, 1_790_000_000).expect("restored");
        let mut role = TrustLog::default();
        assert!(!trust_restored(&mut role, None, r, t, 0));
        assert_eq!(role.trusted, None);
        // `after_step` stores the time shown: still marked.
        store_block(wall.now());
        assert_eq!(block(), Some((t, false)));
        // Neither the mesh nor a GPS time vouches for it here.
        wall.set(t + 700, TimeSource::MeshConsensus).expect("step");
        assert_eq!(block(), Some((t + 700, false)));
        wall.set(t + 800, TimeSource::Gps).expect("step");
        assert_eq!(block(), Some((t + 800, false)));
        // A set by hand does, stepped or slewed.
        wall.set(t + 900, TimeSource::Manual).expect("step");
        assert_eq!(block(), Some((t + 900, true)));
        let mut wall = boot_clock(&ms);
        let r =
            restore_slew(&mut wall, encode_vouched(t, false), 0, 1_790_000_000).expect("restored");
        assert!(!trust_restored(&mut TrustLog::default(), None, r, t, 0));
        wall.set(t - 60, TimeSource::Manual).expect("slew");
        store_block(wall.now());
        assert_eq!(block(), Some((t, true)));
    }

    /// With the board's guard, `trust_restored` hands the mark to it: the block stays marked
    /// until the guard vouches for the time.
    #[test]
    fn an_unvouched_restored_time_is_handed_to_the_guard() {
        let _statics = crate::lock_statics();
        let t = 1_800_000_000;
        let ms = core::cell::Cell::new(0);
        let mut wall = boot_clock(&ms);
        let r =
            restore_slew(&mut wall, encode_vouched(t, false), 0, 1_790_000_000).expect("restored");
        let mut role = TrustLog::default();
        let h = crate::gps::GpsHandle;
        assert!(!trust_restored(&mut role, Some(&h), r, t, 0));
        assert_eq!(role.trusted, None);
        assert!(!h.time_vouched());
        store_block(wall.now());
        assert_eq!(block(), Some((t, false)));
        // The guard vouches (here a set by hand): so does the block.
        h.with_guard(&mut GpsGuard::clock_set_manually);
        store_block(wall.now());
        assert_eq!(block(), Some((t, true)));
    }

    /// A vouched-for block is rewritten vouched for and trusted, with or without a guard.
    #[test]
    fn a_vouched_restored_block_stays_vouched() {
        let _statics = crate::lock_statics();
        let t = 1_800_000_000;
        let ms = core::cell::Cell::new(0);
        let h = crate::gps::GpsHandle;
        for gps in [None, Some(&h as &dyn GpsLink)] {
            let mut wall = boot_clock(&ms);
            // A restored mark left from an earlier boot in this process does not stick.
            crate::gps::set_restored_unvouched(true);
            let r = restore_slew(&mut wall, encode(t), 0, 1_790_000_000).expect("restored");
            assert!(r.vouched);
            assert_eq!(block(), Some((t, true)));
            let mut role = TrustLog::default();
            assert!(trust_restored(&mut role, gps, r, t, 0));
            assert_eq!(role.trusted, Some((t, None)));
            store_block(wall.now());
            assert_eq!(block(), Some((t, true)));
        }
    }

    #[test]
    fn clamp_raises_an_early_time_and_keeps_the_rest() {
        let build = 1_790_000_000;
        // Earlier than the build: raised to it.
        assert_eq!(
            decode(clamp_restored(encode(1_780_000_000), build)),
            Some(build)
        );
        // Later or equal: untouched.
        let w = encode(1_800_000_000);
        assert_eq!(clamp_restored(w, build), w);
        let w = encode(build);
        assert_eq!(clamp_restored(w, build), w);
        // Invalid block: untouched (and still rejected).
        let junk = [1, 2, 3];
        assert_eq!(clamp_restored(junk, build), junk);
        assert_eq!(decode(clamp_restored(junk, build)), None);
    }

    #[test]
    fn clamp_rejects_a_time_far_past_the_build() {
        let build = 1_795_700_000;
        let top = max_valid(build);
        assert_eq!(top, build + 630_720_000);
        assert_eq!(decode(clamp_restored(encode(top), build)), Some(top));
        assert_eq!(decode(clamp_restored(encode(top + 1), build)), None);
        assert_eq!(decode(clamp_restored(encode(u32::MAX - 1), build)), None);
        // A build epoch near the end of u32 saturates instead of wrapping.
        assert_eq!(max_valid(u32::MAX), u32::MAX);
    }

    #[test]
    fn storable_times_are_bounded_both_ways() {
        let build = 1_795_700_000;
        assert!(!is_storable(0, build));
        assert!(!is_storable(MIN_VALID_TIME, build));
        assert!(is_storable(MIN_VALID_TIME + 1, build));
        assert!(is_storable(max_valid(build), build));
        assert!(!is_storable(max_valid(build) + 1, build));
        assert!(!is_storable(3_819_800_313, build));
    }

    #[test]
    fn round_trip() {
        let t = 1_800_000_000;
        assert_eq!(decode(encode(t)), Some(t));
    }

    #[test]
    fn rejects_damage_and_implausible_times() {
        let mut w = encode(1_800_000_000);
        w[0] ^= 1;
        assert_eq!(decode(w), None);
        let mut w = encode(1_800_000_000);
        w[2] ^= 1 << 31;
        assert_eq!(decode(w), None);
        let mut w = encode(1_800_000_000);
        w[1] += 1;
        assert_eq!(decode(w), None);
        assert_eq!(decode([0; 3]), None);
        assert_eq!(decode(encode(MIN_VALID_TIME)), None);
        assert_eq!(decode(encode(MIN_VALID_TIME + 1)), Some(MIN_VALID_TIME + 1));
        assert_eq!(decode(encode(0)), None);
    }

    #[test]
    fn restore_sets_the_clock_from_a_valid_block() {
        use core::cell::Cell;
        #[derive(Clone, Copy)]
        struct Ms<'a>(&'a Cell<u32>);
        impl MillisClock for Ms<'_> {
            fn millis(&self) -> u32 {
                self.0.get()
            }
        }
        struct Counting<'a>(&'a Cell<u32>);
        impl RtcSink for Counting<'_> {
            fn write(&mut self, t: u32) {
                self.0.set(t);
            }
        }
        let ms = Cell::new(0);
        let written = Cell::new(0);
        let mut wall = WallClock::with_sink(Ms(&ms), Counting(&written), 0);
        assert_eq!(restore(&mut wall, [0; 3]), None);
        assert_eq!(wall.now(), 0);
        assert_eq!(
            restore(&mut wall, encode(1_800_000_000)),
            Some(1_800_000_000)
        );
        assert_eq!(wall.now(), 1_800_000_000);
        // The clock may step back at boot.
        assert_eq!(
            restore(&mut wall, encode(1_790_000_000)),
            Some(1_790_000_000)
        );
        assert_eq!(wall.now(), 1_790_000_000);
        // A damaged block changes nothing.
        let mut bad = encode(1_900_000_000);
        bad[2] ^= 1;
        assert_eq!(restore(&mut wall, bad), None);
        assert_eq!(wall.now(), 1_790_000_000);
        assert_eq!(written.get(), 1_790_000_000);
    }

    /// A reset in the middle of a slew: the retained block holds the time shown at the last role
    /// step (never the slew target, which is earlier), so the restored clock is not behind any
    /// time already sent, and the lead that was left is dropped.
    #[test]
    fn a_reset_during_a_slew_restores_the_time_shown() {
        use core::cell::Cell;
        #[derive(Clone, Copy)]
        struct Ms<'a>(&'a Cell<u32>);
        impl MillisClock for Ms<'_> {
            fn millis(&self) -> u32 {
                self.0.get()
            }
        }
        struct Store<'a>(&'a Cell<u32>);
        impl RtcSink for Store<'_> {
            fn write(&mut self, t: u32) {
                self.0.set(t);
            }
        }
        let retained = Cell::new(0);
        let ms = Cell::new(0);
        let mut wall = WallClock::with_sink(Ms(&ms), Store(&retained), 0);
        let start = 1_800_000_000;
        wall.set(start, TimeSource::Manual).unwrap();
        assert_eq!(retained.get(), start);
        // Set 100 s back: slewed, and the retained block keeps the time shown.
        wall.set(start - 100, TimeSource::Manual).unwrap();
        assert_eq!(retained.get(), start);
        let mut shown = start;
        // The role steps once a second and stores the time shown, as `after_step` does.
        for t in (1_000..=300_000).step_by(1_000) {
            ms.set(t);
            shown = wall.now();
            retained.set(shown);
        }
        // 300 s at 11/12: 275 s on the clock, 25 s of the 100 s lead gone.
        assert_eq!(shown, start + 275);
        assert_eq!(wall.slew_remaining_ms(), 75_000);
        // The node resets: a new clock restored from the block.
        let ms2 = Cell::new(0);
        let kept = Cell::new(0);
        let mut next = WallClock::with_sink(Ms(&ms2), Store(&kept), 0);
        assert_eq!(restore(&mut next, encode(retained.get())), Some(shown));
        assert!(
            next.now() >= shown,
            "the restored clock is behind what was sent"
        );
        // The rest of the lead is dropped: the clock runs at full speed from here.
        assert_eq!(next.slew_remaining_ms(), 0);
        ms2.set(10_000);
        assert_eq!(next.now(), shown + 10);
    }

    #[derive(Clone, Copy)]
    struct Ms2<'a>(&'a core::cell::Cell<u32>);
    impl MillisClock for Ms2<'_> {
        fn millis(&self) -> u32 {
            self.0.get()
        }
    }
    struct Keep<'a>(&'a core::cell::Cell<u32>);
    impl RtcSink for Keep<'_> {
        fn write(&mut self, t: u32) {
            self.0.set(t);
        }
    }

    #[test]
    fn the_estimate_keeps_the_lead_until_the_slew_would_have_ended() {
        assert_eq!(lead_after(1_000, 100, 1_000), 100);
        assert_eq!(lead_after(1_000, 100, 1_000 + 1_199), 100);
        // 100 s of lead take 1,200 s to slew away.
        assert_eq!(lead_after(1_000, 100, 1_000 + 1_200), 0);
        assert_eq!(lead_after(1_000, 100, 999), 0);
        assert_eq!(lead_after(1_000, 0, 1_000), 0);
        assert_eq!(lead_after(u32::MAX - 5, 3, u32::MAX), 3);
    }

    #[test]
    fn the_lead_word_is_bound_to_the_time_stored_with_it() {
        let w = encode_lead(1_800_000_000, 7_200);
        assert_eq!(decode_lead(w, 1_800_000_000), Some(7_200));
        // Another time, a changed lead, a zero lead and power-on zero are no lead.
        assert_eq!(decode_lead(w, 1_800_000_001), None);
        assert_eq!(decode_lead(w + (1 << 8), 1_800_000_000), None);
        assert_eq!(
            decode_lead(encode_lead(1_800_000_000, 0), 1_800_000_000),
            None
        );
        assert_eq!(decode_lead(0, 1_800_000_000), None);
        // A lead past 24 bits is cut.
        assert_eq!(decode_lead(encode_lead(5, u32::MAX), 5), Some(0x00FF_FFFF));
    }

    /// A reset in the middle of a 2 h slew: the clock comes back showing the time shown (no
    /// second repeats) and resumes the slew towards the true time, which the role anchors.
    #[test]
    fn a_reset_during_a_long_slew_resumes_it() {
        // `restore_slew` records the block's mark in the GPS statics.
        let _statics = crate::lock_statics();
        let build = 1_790_000_000;
        let true_time = 1_800_000_000;
        let (retained, lead_words) = (core::cell::Cell::new(0), core::cell::Cell::new(0u32));
        let ms = core::cell::Cell::new(0);
        let kept = core::cell::Cell::new(0);
        let mut wall = WallClock::with_sink(Ms2(&ms), Keep(&kept), 0);
        wall.set(true_time + 7_200, TimeSource::Manual).unwrap();
        wall.set(true_time, TimeSource::Manual).unwrap(); // 2 h ahead: slew
        let mut last = wall.now();
        for t in (1_000..=600_000).step_by(1_000) {
            ms.set(t);
            let shown = wall.now();
            assert!(shown >= last);
            last = shown;
            // `after_step`: the time shown and the lead left.
            retained.set(shown);
            lead_words.set(encode_lead(shown, wall.slew_remaining_ms() / 1000));
        }
        // 600 s at 11/12: 550 s on the clock, 50 s of the lead gone.
        assert_eq!(last, true_time + 7_200 + 550);
        // The reset.
        let ms2 = core::cell::Cell::new(0);
        let mut next = WallClock::with_sink(Ms2(&ms2), Keep(&kept), 0);
        let r = restore_slew(&mut next, encode(retained.get()), lead_words.get(), build)
            .expect("restored");
        assert_eq!(r.shown, last);
        let target = r.target.expect("slewing again");
        // The target is the true time (the shown time less the lead left), and the clock does not
        // go back: it shows the time shown and runs at 11/12 towards the target.
        assert_eq!(target, last - (7_200 - 50));
        assert_eq!(next.now(), last);
        assert_eq!(next.slew_remaining_ms() / 1000, 7_200 - 50);
        ms2.set(12_000);
        assert_eq!(next.now(), last + 11);
        // Stale or foreign lead words resume nothing.
        let mut plain = WallClock::with_sink(Ms2(&ms2), Keep(&kept), 0);
        let stale = encode_lead(last - 1, 7_150);
        let r = restore_slew(&mut plain, encode(retained.get()), stale, build).unwrap();
        assert_eq!((r.target, plain.now()), (None, last));
        // A target before the build day is not believed.
        let mut early = WallClock::with_sink(Ms2(&ms2), Keep(&kept), 0);
        let long = encode_lead(last, last - build + 1);
        let r = restore_slew(&mut early, encode(retained.get()), long, build).unwrap();
        assert_eq!(r.target, None);
    }

    /// The firmware's build day in the keeper tests.
    const BUILD: u32 = 1_795_700_000;

    /// The retained block and keeper of the `clkreboot` test, wired as the firmware wires them.
    static KEPT_BLOCK: std::sync::Mutex<Kept> = std::sync::Mutex::new(Kept {
        clock: [0; 3],
        lead: 0,
    });
    static KEEPER: Keeper = Keeper::new();

    fn write_kept(k: Kept) {
        *KEPT_BLOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = k;
    }

    fn kept() -> Kept {
        *KEPT_BLOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The next boot's clock, restored from the block.
    fn next_boot() -> (Option<u32>, u32) {
        let ms = core::cell::Cell::new(0);
        let unused = core::cell::Cell::new(0);
        let mut wall = WallClock::with_sink(Ms2(&ms), Keep(&unused), 0);
        let k = kept();
        let r = restore_slew(&mut wall, clamp_restored(k.clock, BUILD), k.lead, BUILD);
        (r.map(|r| r.shown), wall.now())
    }

    /// `clkreboot`: its set and the estimate made just before the reset leave no time to restore.
    #[test]
    fn a_set_to_a_time_too_early_to_keep_discards_the_retained_one() {
        // `restore_slew` and `encode_now` use the GPS statics.
        let _statics = crate::lock_statics();
        fn set_block(t: u32) {
            if let Some(k) = KEEPER.set(t, 0, BUILD) {
                write_kept(k);
            }
        }
        /// What `reboot` does: the estimate, if there is one.
        fn reboot_at(now_ms: u32) {
            if let Some(k) = KEEPER.estimate(now_ms, BUILD) {
                write_kept(k);
            }
        }
        let t = BUILD + 90 * 86_400;
        let clkreboot = 1_715_770_351;
        let ms = core::cell::Cell::new(0);
        let mut wall = WallClock::with_sink(Ms2(&ms), RetainedSink { store: set_block }, 0);

        // A normal reboot restores the time, plus the uptime.
        wall.set(t, TimeSource::Manual).expect("step");
        reboot_at(5_000);
        assert_eq!(next_boot(), (Some(t + 5), t + 5));

        // With a slew lead kept as well, `clkreboot` leaves neither.
        let lead = KEEPER.store_lead(t, 600);
        write_kept(Kept { lead, ..kept() });
        wall.set(clkreboot, TimeSource::ClockReboot).expect("step");
        assert_eq!(wall.now(), clkreboot);
        assert_eq!(
            kept(),
            Kept {
                clock: [0; 3],
                lead: 0
            }
        );
        // `after_step` does not store the unset clock, and the estimate has nothing to write.
        assert_eq!(KEEPER.store(wall.now(), 1_000, BUILD), None);
        reboot_at(6_000);
        assert_eq!(
            kept(),
            Kept {
                clock: [0; 3],
                lead: 0
            }
        );
        assert_eq!(next_boot(), (None, 0));

        // A time set again before the reset is kept.
        wall.set(t + 100, TimeSource::Manual).expect("step");
        reboot_at(2_000);
        assert_eq!(next_boot(), (Some(t + 102), t + 102));
    }

    #[test]
    fn a_stored_time_that_cannot_be_kept_leaves_the_kept_one() {
        let _statics = crate::lock_statics();
        let keeper = Keeper::new();
        let t = BUILD + 100;
        assert!(keeper.store(t, 0, BUILD).is_some());
        for bad in [0, MIN_VALID_TIME, max_valid(BUILD) + 1] {
            assert_eq!(keeper.store(bad, 1_000, BUILD), None, "time {bad}");
        }
        assert_eq!(
            keeper.estimate(3_000, BUILD).map(|k| decode(k.clock)),
            Some(Some(t + 3))
        );
    }

    #[test]
    fn only_a_set_too_early_to_keep_discards() {
        let _statics = crate::lock_statics();
        for early in [0, MIN_VALID_TIME] {
            let keeper = Keeper::new();
            assert!(keeper.store(BUILD, 0, BUILD).is_some());
            let k = keeper.set(early, 0, BUILD).expect("written");
            assert_eq!((decode(k.clock), k.lead), (None, 0), "time {early}");
            assert_eq!(keeper.estimate(1_000, BUILD), None, "time {early}");
        }
        // A time too far ahead (a typo, a broken GPS date) leaves the good one.
        for late in [max_valid(BUILD) + 1, u32::MAX] {
            let keeper = Keeper::new();
            assert!(keeper.store(BUILD, 0, BUILD).is_some());
            assert_eq!(keeper.set(late, 0, BUILD), None, "time {late}");
            assert_eq!(
                keeper.estimate(1_000, BUILD).map(|k| decode(k.clock)),
                Some(Some(BUILD + 1)),
                "time {late}"
            );
        }
        for good in [MIN_VALID_TIME + 1, max_valid(BUILD)] {
            let k = Keeper::new().set(good, 0, BUILD).expect("kept");
            assert_eq!(decode(k.clock), Some(good));
        }
    }

    #[test]
    fn the_estimate_needs_a_stored_time() {
        assert_eq!(Keeper::new().estimate(123_456, BUILD), None);
    }

    #[test]
    fn the_estimate_adds_whole_seconds_of_uptime() {
        let _statics = crate::lock_statics();
        let keeper = Keeper::new();
        let t = BUILD;
        let at = |ms| keeper.estimate(ms, BUILD).and_then(|k| decode(k.clock));
        keeper.set(t, 1_000, BUILD);
        assert_eq!(at(1_000), Some(t));
        assert_eq!(at(1_999), Some(t));
        assert_eq!(at(2_000), Some(t + 1));
        // Stored 1 s before the 49.7-day wrap of the millisecond clock, read 2.5 s later.
        keeper.set(t, u32::MAX - 999, BUILD);
        assert_eq!(at(1_500), Some(t + 2));
        // An estimate past the upper bound is not written.
        keeper.set(max_valid(BUILD), 0, BUILD);
        assert_eq!(keeper.estimate(1_000, BUILD), None);
    }

    #[test]
    fn the_estimate_rebinds_the_slew_lead() {
        let _statics = crate::lock_statics();
        let keeper = Keeper::new();
        let t = BUILD;
        keeper.set(t, 0, BUILD);
        assert_eq!(keeper.store_lead(t, 100), encode_lead(t, 100));
        let k = keeper.estimate(10_000, BUILD).expect("kept");
        assert_eq!(decode_lead(k.lead, t + 10), Some(100));
        // 100 s of lead are gone after 1,200 s.
        let k = keeper.estimate(1_200_000, BUILD).expect("kept");
        assert_eq!(decode_lead(k.lead, t + 1_200), None);
    }

    #[test]
    fn sink_calls_store() {
        use core::sync::atomic::{AtomicU32, Ordering};
        static LAST: AtomicU32 = AtomicU32::new(0);
        fn store(t: u32) {
            LAST.store(t, Ordering::Relaxed);
        }
        let mut s = RetainedSink { store };
        s.write(42);
        assert_eq!(LAST.load(Ordering::Relaxed), 42);
    }
}

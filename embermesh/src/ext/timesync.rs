//! `MeshTimeSync`: mesh clock consensus from signed advert timestamps. A port of
//! ZephCore `helpers/MeshTimeSync.{h,cpp}`.
//!
//! A role feeds it signature-verified adverts ([`MeshTimeSync::note_advert`]; hops at most 3,
//! never share rebroadcasts) and ticks it from its loop ([`MeshTimeSync::run_tick`]). The tick
//! runs ZephCore's shared policy: a 7-day suppression armed by any manual or GPS clock set
//! ([`MeshTimeSync::note_manual_sync`]), forward-only roles skip backward steps, a step is
//! capped at one hour, and steps are at least 6 h apart. It returns the new wall time for the
//! role to apply with [`TimeSource::MeshConsensus`](meshcore::time::TimeSource) and then shift
//! its own wall-clock bookkeeping by [`MeshTimeSync::last_step_delta`].
//!
//! Every policy timer is anchored on uptime, never on the wall clock, so the steps it governs
//! cannot distort them. Uptime is kept in whole seconds from the wrapping millisecond clock
//! the roles run on; the sync must therefore see the clock at least once per 49.7 days (the
//! roles call it every step).
//!
//! All state is zero in [`MeshTimeSync::new(false)`](MeshTimeSync::new), so a role holding one
//! can live in `.bss`.

use core::fmt::{self, Write as _};

/// `MESHTIMESYNC_TABLE_SIZE`: senders tracked.
pub const TABLE_SIZE: usize = 32;
/// `MESHTIMESYNC_QUORUM`: eligible voters a normal evaluation needs.
pub const QUORUM: u8 = 6;
/// Adverts that arrived over more hops than this are ignored.
pub const HOP_CAP: u8 = 3;
/// Half-width of a vote's interval at 0 hops, seconds.
pub const RADIUS_BASE_SECS: i32 = 150;
/// Added to the half-width per hop, seconds.
pub const RADIUS_PER_HOP_SECS: i32 = 15;
/// A sender is tenured after this long in the table.
pub const TENURE_SECS: u32 = 60 * 60;
/// Adverts a sender needs in its tenure.
pub const TENURE_MIN_ADVERTS: u16 = 2;
/// A sample older than this no longer votes.
pub const MAX_SAMPLE_AGE_SECS: u32 = 5 * 24 * 3600;
/// A tenured sender silent this long may be evicted.
pub const MATURE_SILENT_EVICT_SECS: u32 = 24 * 3600;
/// Fixed part of the sender-consistency tolerance, seconds.
pub const CONSISTENCY_BASE_SECS: i64 = 45;
/// Proportional part of the tolerance, parts per million (beyond crystal physics).
pub const CONSISTENCY_PPM: i64 = 150;
/// Spacing of evaluations.
pub const EVAL_INTERVAL_SECS: u32 = 15 * 60;
/// Skew at or below this shows as "ok" in the status.
pub const DEAD_BAND_SECS: i64 = 5 * 60;
/// Skew below this is left alone.
pub const STEP_TRIGGER_SECS: i64 = 10 * 60;
/// A step is capped at this many seconds either way.
pub const STEP_CAP_SECS: i64 = 3600;
/// Minimum time between applied steps.
pub const STEP_INTERVAL_SECS: u32 = 6 * 3600;
/// How long a manual or GPS set suppresses mesh steps.
pub const SUPPRESS_SECS: u32 = 7 * 24 * 3600;
/// Drift a trusted clock can have, parts per million.
pub const PEDIGREE_PPM: i64 = 300;
/// Fixed part of the drift envelope, seconds.
pub const PEDIGREE_BASE_SECS: i64 = 10 * 60;
/// How far past the build time a bootstrap step may put the clock (730 days).
pub const BOOTSTRAP_MAX_AHEAD_SECS: i64 = 730 * 24 * 3600;
/// Votes bootstrap mode needs.
pub const BOOTSTRAP_QUORUM: u8 = 3;
/// Tenure a sender needs before it counts toward vouching for a GPS time
/// ([`MeshTimeSync::vouches_for_gps`]): 6 h, against the normal hour. A vouch moves the admin
/// replay floor and arms a 7-day suppression, so the keys that grant it must cost more than an
/// hour of adverts.
pub const VOUCH_TENURE_SECS: u32 = 6 * 3600;
/// Adverts a sender needs in its tenure to count toward vouching for a GPS time.
pub const VOUCH_MIN_ADVERTS: u16 = 3;
/// Table slots that senders short of the vouch tenure ([`VOUCH_TENURE_SECS`] and
/// [`VOUCH_MIN_ADVERTS`]) may hold between them (embermesh hardening): fresh keys cannot fill the
/// table, so the rest stays for senders that earned the long tenure. A newcomer is admitted to a
/// free slot only while fewer hold one; past that it may only displace one of them.
pub const YOUNG_SLOTS_MAX: usize = 8;
/// How long a repeater, room server or sensor holds its automatic adverts while its clock's GPS
/// time is not vouched for, at most: 24 h of uptime from when the hold began
/// ([`advert_hold_released`](MeshTimeSync::advert_hold_released)). The wall clock may be the
/// spoofed one, so it does not count.
pub const ADVERT_HOLD_MAX_SECS: u32 = 24 * 3600;

/// Bytes of a sender's public key that name it. 8 is a security floor, not a tuning knob: a
/// shorter prefix lets an attacker grind key pairs that collide with a tenured honest voter.
const PREFIX: usize = 8;

/// Who votes: the tenure in seconds, the adverts in it, and, if set, the uptime before which the
/// tenure must have begun.
type Voters = (u32, u16, Option<u32>);

/// One tracked sender.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Slot {
    prefix: [u8; PREFIX],
    /// Latest advert timestamp = the vote.
    advert_ts: u32,
    /// Uptime when it arrived: skew is recomputed at evaluation time, so a local clock step
    /// never stales stored samples.
    arrival_uptime: u32,
    /// Tenure start.
    first_uptime: u32,
    /// Adverts this tenure.
    count: u16,
    /// Precision hint only, never a trust signal.
    hops: u8,
    used: bool,
}

/// What an evaluation decided.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum VerdictType {
    /// Nothing to report (between evaluations, or in band).
    #[default]
    None,
    Abstain,
    Step,
}

/// Why an evaluation did not step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Reason {
    #[default]
    None,
    /// `|skew|` below the step trigger.
    InBand,
    /// No eligible voters.
    NoData,
    NoQuorum,
    NoMajority,
    /// A manual or GPS clock set less than 7 days ago.
    Suppressed,
    /// Less than 6 h since the last applied step.
    RateLimited,
    /// The drift-envelope physics veto.
    Pedigree,
}

impl Reason {
    /// `reasonStr`.
    const fn text(self) -> &'static str {
        match self {
            Self::InBand => "in-band",
            Self::NoData => "no-data",
            Self::NoQuorum => "no-quorum",
            Self::NoMajority => "no-majority",
            Self::Suppressed => "suppressed",
            Self::RateLimited => "rate-limited",
            Self::Pedigree => "pedigree-veto",
            Self::None => "-",
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Consensus {
    /// At least one eligible vote and an intersection computed.
    valid: bool,
    eligible: u8,
    /// Votes inside the best intersection.
    votes_for: u8,
    votes_against: u8,
    /// Consensus skew midpoint (positive: our clock is behind).
    mid: i64,
    /// Intersection half-width.
    radius: i32,
}

#[derive(Clone, Copy, Debug, Default)]
struct Verdict {
    kind: VerdictType,
    reason: Reason,
    /// Seconds to add to the clock (steps only).
    delta: i64,
    bootstrap: bool,
    consensus: Consensus,
}

/// What [`MeshTimeSync::run_tick`] decided.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimeSyncOutcome {
    /// New wall-clock time in Unix seconds, if the tick decided to step the clock. The role
    /// sets it with `TimeSource::MeshConsensus` and shifts its bookkeeping by
    /// [`MeshTimeSync::last_step_delta`].
    pub new_time: Option<u32>,
}

/// Mesh-consensus time sync: 32 slots fed from verified adverts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MeshTimeSync {
    slots: [Slot; TABLE_SIZE],
    /// Wall times below this are a provably dead clock (0 disables bootstrap).
    build_epoch: u32,
    forward_only: bool,
    next_eval_uptime: u32,
    suppress_uptime: u32,
    suppressed: bool,
    pedigree_uptime: u32,
    pedigree: bool,
    last_step_uptime: u32,
    stepped_once: bool,
    evals: u32,
    abstains: u32,
    steps: u32,
    bootstrap_steps: u32,
    backward_skips: u32,
    last_step_delta: i64,
    /// The clock holds a GPS time that is not vouched for
    /// ([`note_gps_unvouched`](Self::note_gps_unvouched)), set at uptime `gps_set_uptime`.
    gps_unvouched: bool,
    gps_set_uptime: u32,
    /// The clock's time when it was (the GPS time).
    gps_time: u32,
    /// A mesh step the clock took brought it within [`crate::gps::VOUCH_TOL_SECS`] of the GPS
    /// time ([`note_mesh_step_taken`](MeshTimeSync::note_mesh_step_taken)).
    hold_released: bool,
    /// Uptime keeping, from the wrapping millisecond clock.
    last_ms: u32,
    rem_ms: u32,
    uptime_secs: u32,
}

/// Clamps a skew to a printable `long` (display only).
fn clampl(v: i64) -> i64 {
    v.clamp(-2_000_000_000, 2_000_000_000)
}

impl MeshTimeSync {
    /// A sync with `forward_only` set for the companion and cleared for the repeater. With
    /// `false` every byte is zero. Bootstrap is off until [`with_build_epoch`](Self::with_build_epoch).
    pub const fn new(forward_only: bool) -> Self {
        Self {
            slots: [Slot {
                prefix: [0; PREFIX],
                advert_ts: 0,
                arrival_uptime: 0,
                first_uptime: 0,
                count: 0,
                hops: 0,
                used: false,
            }; TABLE_SIZE],
            build_epoch: 0,
            forward_only,
            next_eval_uptime: 0,
            suppress_uptime: 0,
            suppressed: false,
            pedigree_uptime: 0,
            pedigree: false,
            last_step_uptime: 0,
            stepped_once: false,
            evals: 0,
            abstains: 0,
            steps: 0,
            bootstrap_steps: 0,
            backward_skips: 0,
            last_step_delta: 0,
            gps_unvouched: false,
            gps_set_uptime: 0,
            gps_time: 0,
            hold_released: false,
            last_ms: 0,
            rem_ms: 0,
            uptime_secs: 0,
        }
    }

    /// Sets the build time (`FIRMWARE_BUILD_EPOCH`): a wall clock below it counts as dead and
    /// puts the sync in bootstrap mode. 0 turns bootstrap off.
    #[must_use]
    pub const fn with_build_epoch(mut self, build_epoch: u32) -> Self {
        self.build_epoch = build_epoch;
        self
    }

    /// The firmware build time this sync bounds its bootstrap step by (UNIX seconds).
    pub const fn build_epoch(&self) -> u32 {
        self.build_epoch
    }

    /// Whether the mesh agrees that the time is `t` (UNIX seconds, at `now_ms`): a consensus of
    /// at least [`QUORUM`] eligible senders, a strict majority of all eligible senders (as a
    /// step needs), whose midpoint lies within `tol_secs` of `t`. It only reads the table, so
    /// it works whether or not the sync is enabled; a node that has heard too few adverts never
    /// corroborates.
    pub fn corroborates(&self, now_ms: u32, t: u32, tol_secs: u32) -> bool {
        self.corroborates_at(self.peek(now_ms), t, tol_secs)
    }

    fn corroborates_at(&self, up: u32, t: u32, tol_secs: u32) -> bool {
        self.agrees(t, up, (TENURE_SECS, TENURE_MIN_ADVERTS, None), tol_secs)
    }

    /// Whether the mesh vouches for a GPS time `t` set on an unset clock: as
    /// [`corroborates`](Self::corroborates), but counting only senders tenured for
    /// [`VOUCH_TENURE_SECS`] with [`VOUCH_MIN_ADVERTS`] adverts, and never for a `t` past the
    /// bootstrap ceiling (the build time plus [`BOOTSTRAP_MAX_AHEAD_SECS`]). A node that rebooted
    /// with an empty table therefore needs hours of adverts before the mesh can vouch. Once the
    /// GPS time is set ([`note_gps_unvouched`](Self::note_gps_unvouched)), only senders whose
    /// tenure began before that count: keys made after a spoofed time appeared never vouch for
    /// it, however long they keep advertising.
    pub fn vouches_for_gps(&self, now_ms: u32, t: u32, tol_secs: u32) -> bool {
        self.vouches_for_gps_at(self.peek(now_ms), t, tol_secs)
    }

    fn vouches_for_gps_at(&self, up: u32, t: u32, tol_secs: u32) -> bool {
        let heard_before = self.gps_unvouched.then_some(self.gps_set_uptime);
        i64::from(t) <= i64::from(self.build_epoch) + BOOTSTRAP_MAX_AHEAD_SECS
            && self.agrees(
                t,
                up,
                (VOUCH_TENURE_SECS, VOUCH_MIN_ADVERTS, heard_before),
                tol_secs,
            )
    }

    /// The clock holds a GPS time that is not vouched for (set on an unset clock, or restored at
    /// boot as such): from the first call until
    /// [`note_gps_vouched`](Self::note_gps_vouched), [`vouches_for_gps`](Self::vouches_for_gps)
    /// counts only senders whose tenure began before it, and the automatic adverts are held for
    /// at most [`ADVERT_HOLD_MAX_SECS`] from it. `clock` is the wall clock now (the GPS time).
    /// Later calls keep the first time.
    pub fn note_gps_unvouched(&mut self, now_ms: u32, clock: u32) {
        let up = self.touch(now_ms);
        self.note_gps_unvouched_at(up, clock);
    }

    fn note_gps_unvouched_at(&mut self, up: u32, clock: u32) {
        if !self.gps_unvouched {
            self.gps_unvouched = true;
            self.gps_set_uptime = up;
            self.gps_time = clock;
            self.hold_released = false;
        }
    }

    /// Whether the automatic adverts held for an unvouched GPS time may go again: 24 h of uptime
    /// after the hold began ([`ADVERT_HOLD_MAX_SECS`]), or once a mesh step the clock took brought
    /// it within [`crate::gps::VOUCH_TOL_SECS`] of the GPS time
    /// ([`note_mesh_step_taken`](Self::note_mesh_step_taken)). This vouches for nothing: the time
    /// still anchors no replay floor and nothing is signed with it.
    pub fn advert_hold_released(&self, now_ms: u32) -> bool {
        self.advert_hold_released_at(self.peek(now_ms))
    }

    fn advert_hold_released_at(&self, up: u32) -> bool {
        self.gps_unvouched
            && (self.hold_released || up.wrapping_sub(self.gps_set_uptime) >= ADVERT_HOLD_MAX_SECS)
    }

    /// The clock took the mesh step [`run_tick`](Self::run_tick) returned: the role set it with
    /// `TimeSource::MeshConsensus` and the clock accepted it. `shown` is the time the clock shows
    /// now, after the set. When it lies within [`crate::gps::VOUCH_TOL_SECS`] of the GPS time not
    /// vouched for (run on by the uptime since it was set), the advert hold ends
    /// ([`advert_hold_released`](Self::advert_hold_released)). Call it only after an accepted
    /// set: a refused step left the clock where it was. An accepted backward step that the clock
    /// is still slewing to does not show the new time yet, so it ends nothing either. This
    /// vouches for nothing: the replay floor and the signing anchor do not move.
    pub fn note_mesh_step_taken(&mut self, now_ms: u32, shown: u32) {
        let up = self.touch(now_ms);
        self.note_mesh_step_taken_at(up, shown);
    }

    fn note_mesh_step_taken_at(&mut self, up: u32, shown: u32) {
        if self.gps_unvouched && !self.hold_released {
            let gps_now =
                i64::from(self.gps_time) + i64::from(up.wrapping_sub(self.gps_set_uptime));
            self.hold_released = (i64::from(shown) - gps_now).unsigned_abs()
                <= u64::from(crate::gps::VOUCH_TOL_SECS);
        }
    }

    /// The uptime (seconds) at which the clock took the GPS time not vouched for, if it holds one.
    #[cfg(test)]
    pub(crate) fn gps_set_at(&self) -> Option<u32> {
        self.gps_unvouched.then_some(self.gps_set_uptime)
    }

    /// Moves the start of the unvouched GPS time `secs` back, as if that much uptime had passed.
    #[cfg(test)]
    pub(crate) fn age_gps_hold(&mut self, secs: u32) {
        self.gps_set_uptime = self.gps_set_uptime.wrapping_sub(secs);
    }

    /// The clock's time is vouched for (or set by hand): ends
    /// [`note_gps_unvouched`](Self::note_gps_unvouched).
    pub fn note_gps_vouched(&mut self) {
        self.gps_unvouched = false;
    }

    /// The shared check of [`corroborates`](Self::corroborates) and
    /// [`vouches_for_gps`](Self::vouches_for_gps), counting senders with the given tenure
    /// ([`Voters`]).
    fn agrees(&self, t: u32, up: u32, voters: Voters, tol_secs: u32) -> bool {
        let c = self.consensus_with(t, up, voters);
        c.valid
            && c.votes_for >= QUORUM
            && u16::from(c.votes_for) * 2 > u16::from(c.eligible)
            && c.mid.unsigned_abs() <= u64::from(tol_secs)
    }

    /// `reset`: forgets everything and takes new settings.
    /// An unvouched GPS time stays so ([`note_gps_unvouched`](Self::note_gps_unvouched)), and no
    /// sender of the emptied table was heard before it.
    pub fn reset(&mut self, build_epoch: u32, forward_only: bool) {
        let gps_unvouched = self.gps_unvouched;
        *self = Self::new(forward_only).with_build_epoch(build_epoch);
        self.gps_unvouched = gps_unvouched;
    }

    /// Whether the clock may only step forward.
    pub const fn forward_only(&self) -> bool {
        self.forward_only
    }

    /// Delta of the most recent applied step.
    pub const fn last_step_delta(&self) -> i64 {
        self.last_step_delta
    }

    // ---- uptime -------------------------------------------------------------------------

    /// Folds the wrapping millisecond clock into the uptime in seconds. Call it with every
    /// step's time; a gap over 49.7 days loses whole wraps.
    pub fn touch(&mut self, now_ms: u32) -> u32 {
        let total = u64::from(self.rem_ms) + u64::from(now_ms.wrapping_sub(self.last_ms));
        self.last_ms = now_ms;
        self.rem_ms = (total % 1000) as u32;
        self.uptime_secs = self.uptime_secs.wrapping_add((total / 1000) as u32);
        self.uptime_secs
    }

    /// The uptime [`touch`](Self::touch) would report at `now_ms`, without recording it.
    fn peek(&self, now_ms: u32) -> u32 {
        let total = u64::from(self.rem_ms) + u64::from(now_ms.wrapping_sub(self.last_ms));
        self.uptime_secs.wrapping_add((total / 1000) as u32)
    }

    // ---- feeding ------------------------------------------------------------------------

    fn find(&self, key: &[u8; 32]) -> Option<usize> {
        self.slots
            .iter()
            .position(|s| s.used && s.prefix == key[..PREFIX])
    }

    /// Whether [`note_advert`](Self::note_advert) would consider this sample at all (a cheap
    /// pre-check that lets a caller skip the signature check for a duplicate).
    pub fn would_accept(&self, key: &[u8; 32], advert_ts: u32) -> bool {
        self.find(key)
            .is_none_or(|i| advert_ts > self.slots[i].advert_ts)
    }

    /// Short of the vouch tenure: what [`YOUNG_SLOTS_MAX`] counts.
    fn unproven(s: &Slot, uptime: u32) -> bool {
        !Self::tenured_with(s, uptime, VOUCH_TENURE_SECS, VOUCH_MIN_ADVERTS)
    }

    fn tenured(s: &Slot, uptime: u32) -> bool {
        Self::tenured_with(s, uptime, TENURE_SECS, TENURE_MIN_ADVERTS)
    }

    fn tenured_with(s: &Slot, uptime: u32, tenure_secs: u32, min_adverts: u16) -> bool {
        uptime.wrapping_sub(s.first_uptime) >= tenure_secs && s.count >= min_adverts
    }

    /// Whether the slot counts toward an evaluation. Bootstrap needs the same tenure as the
    /// normal mode (embermesh hardening: ZephCore lets three fresh adverts step a dead clock at
    /// once). The one definition shared by the vote and by the status's "E" marker.
    fn eligible(s: &Slot, uptime: u32) -> bool {
        Self::eligible_with(s, uptime, TENURE_SECS, TENURE_MIN_ADVERTS)
    }

    /// [`eligible`](Self::eligible) with a given tenure: `tenure_secs` in the table and
    /// `min_adverts` adverts in it.
    fn eligible_with(s: &Slot, uptime: u32, tenure_secs: u32, min_adverts: u16) -> bool {
        s.used
            && uptime.wrapping_sub(s.arrival_uptime) <= MAX_SAMPLE_AGE_SECS
            && Self::tenured_with(s, uptime, tenure_secs, min_adverts)
    }

    fn skew(s: &Slot, local_time: u32, uptime: u32) -> i64 {
        // The sender's clock projected forward by our uptime, against our wall clock.
        i64::from(s.advert_ts) + i64::from(uptime.wrapping_sub(s.arrival_uptime))
            - i64::from(local_time)
    }

    /// Feeds one signature-verified advert (`onAdvertHeard`). `hops` is the flood path length
    /// (0 = heard direct); samples over [`HOP_CAP`] are dropped. The caller must not feed share
    /// rebroadcasts (transport codes `{0, 0}`): they replay stale stored adverts and would
    /// churn the sender's tenure.
    pub fn note_advert(&mut self, key: &[u8; 32], advert_ts: u32, hops: u8, now_ms: u32) {
        let up = self.touch(now_ms);
        self.on_advert_heard(key, advert_ts, hops, up);
    }

    fn on_advert_heard(&mut self, key: &[u8; 32], advert_ts: u32, hops: u8, up: u32) {
        if hops > HOP_CAP {
            return;
        }
        if let Some(i) = self.find(key) {
            let s = &mut self.slots[i];
            if advert_ts <= s.advert_ts {
                return; // per-sender monotonic dedup
            }
            let d_up = up.wrapping_sub(s.arrival_uptime);
            let d_ts = advert_ts.wrapping_sub(s.advert_ts);
            let err = i64::from(d_ts) - i64::from(d_up);
            let tol = CONSISTENCY_BASE_SECS + (i64::from(d_up) * CONSISTENCY_PPM) / 1_000_000;
            if err > tol || err < -tol {
                // Rebooted, corrected itself or lying: earn tenure again from scratch.
                s.first_uptime = up;
                s.count = 1;
            } else {
                s.count = s.count.saturating_add(1);
            }
            s.advert_ts = advert_ts;
            s.arrival_uptime = up;
            s.hops = hops;
            return;
        }

        // A sender short of the vouch tenure whose sample expired no longer votes: it gives its
        // slot back, so neighbours that advertised and left do not hold the cap below for good.
        // A live entry and a sender with the vouch tenure are kept. Saturating: a sample
        // stamped later than `up` is not expired (uptime in seconds wraps after 136 years).
        for s in &mut self.slots {
            if s.used
                && Self::unproven(s, up)
                && up.saturating_sub(s.arrival_uptime) > MAX_SAMPLE_AGE_SECS
            {
                *s = Slot::default();
            }
        }
        // Senders short of the vouch tenure hold at most `YOUNG_SLOTS_MAX` slots (embermesh
        // hardening): past that a newcomer takes no free slot and may only displace one of them.
        let unproven = self
            .slots
            .iter()
            .filter(|s| s.used && Self::unproven(s, up))
            .count();
        let capped = unproven >= YOUNG_SLOTS_MAX;
        let free = if capped {
            None
        } else {
            self.slots.iter().position(|s| !s.used)
        };
        let idx = match free {
            Some(i) => i,
            None => {
                // Hop-priority admission: a new sender may only displace a young (not
                // tenure-eligible) entry farther than it, or a mature one silent over 24 h; an
                // entry as close as the newcomer, or closer, is never displaced. Among candidates
                // the farthest goes, then the lowest count, then the stalest.
                let mut best: Option<usize> = None;
                for (i, c) in self.slots.iter().enumerate() {
                    let young = !Self::tenured(c, up);
                    let silent = up.wrapping_sub(c.arrival_uptime) > MATURE_SILENT_EVICT_SECS;
                    if !c.used
                        || (!young && !silent)
                        || c.hops <= hops
                        || (capped && !Self::unproven(c, up))
                    {
                        continue;
                    }
                    let better = match best {
                        None => true,
                        Some(b) => {
                            let b = &self.slots[b];
                            c.hops > b.hops
                                || (c.hops == b.hops && c.count < b.count)
                                || (c.hops == b.hops
                                    && c.count == b.count
                                    && c.arrival_uptime < b.arrival_uptime)
                        }
                    };
                    if better {
                        best = Some(i);
                    }
                }
                match best {
                    Some(i) => i,
                    None => return, // full of closer or protected senders
                }
            }
        };
        self.slots[idx] = Slot {
            prefix: key[..PREFIX].try_into().unwrap_or([0; PREFIX]),
            advert_ts,
            arrival_uptime: up,
            first_uptime: up,
            count: 1,
            hops,
            used: true,
        };
    }

    /// A manual clock set (CLI `time`/`clock sync`, app time set, SNTP) or a GPS fix: arms the
    /// 7-day suppression window and the drift-envelope pedigree (`noteManualSync`,
    /// `noteGPSSync`). Suppression gates bootstrap too.
    pub fn note_manual_sync(&mut self, now_ms: u32) {
        let up = self.touch(now_ms);
        self.suppress_uptime = up;
        self.suppressed = true;
        self.pedigree_uptime = up;
        self.pedigree = true;
    }

    fn is_suppressed(&self, up: u32) -> bool {
        self.suppressed && up.wrapping_sub(self.suppress_uptime) < SUPPRESS_SECS
    }

    fn suppress_remaining(&self, up: u32) -> u32 {
        if self.is_suppressed(up) {
            SUPPRESS_SECS - up.wrapping_sub(self.suppress_uptime)
        } else {
            0
        }
    }

    // ---- evaluation ---------------------------------------------------------------------

    /// Marzullo endpoint sweep over the eligible votes: the interval intersection with the most
    /// votes. There are no absolute outlier thresholds against our own clock, so a local clock
    /// at epoch 0 still finds the true cluster.
    fn consensus(&self, local_time: u32, up: u32) -> Consensus {
        self.consensus_with(local_time, up, (TENURE_SECS, TENURE_MIN_ADVERTS, None))
    }

    /// [`consensus`](Self::consensus) over the senders with the given tenure ([`Voters`]).
    fn consensus_with(&self, local_time: u32, up: u32, voters: Voters) -> Consensus {
        let (tenure_secs, min_adverts, heard_before) = voters;
        let mut c = Consensus::default();
        let mut val = [0i64; 2 * TABLE_SIZE];
        let mut typ = [0i8; 2 * TABLE_SIZE];
        let mut n = 0u8;
        let mut m = 0usize;
        for s in &self.slots {
            if !Self::eligible_with(s, up, tenure_secs, min_adverts)
                || heard_before.is_some_and(|b| s.first_uptime >= b)
            {
                continue;
            }
            let skew = Self::skew(s, local_time, up);
            let r = i64::from(RADIUS_BASE_SECS + RADIUS_PER_HOP_SECS * i32::from(s.hops));
            val[m] = skew - r;
            typ[m] = 1;
            m += 1;
            val[m] = skew + r;
            typ[m] = -1;
            m += 1;
            n += 1;
        }
        c.eligible = n;
        if n == 0 {
            return c;
        }
        // Insertion sort by value; starts before ends at equal values so touching intervals
        // count as overlapping.
        for i in 1..m {
            let (v, t) = (val[i], typ[i]);
            let mut j = i;
            while j > 0 && (val[j - 1] > v || (val[j - 1] == v && typ[j - 1] < t)) {
                val[j] = val[j - 1];
                typ[j] = typ[j - 1];
                j -= 1;
            }
            val[j] = v;
            typ[j] = t;
        }
        let (mut cur, mut best, mut best_idx) = (0i32, 0i32, 0usize);
        for (i, &t) in typ[..m].iter().enumerate() {
            cur += i32::from(t);
            if t > 0 && cur > best {
                best = cur;
                best_idx = i;
            }
        }
        let lo = val[best_idx];
        // The next endpoint always exists and, at the maximum, is an end: a start would have
        // raised the count past `best`.
        let hi = val[best_idx + 1];
        c.valid = true;
        c.votes_for = best as u8; // at most 32
        c.votes_against = n - c.votes_for;
        c.mid = (lo + hi) / 2;
        c.radius = ((hi - lo) / 2) as i32;
        c
    }

    /// The full policy, without pacing or counters (`evaluateNow`).
    fn evaluate_now(&self, local_time: u32, up: u32) -> Verdict {
        let mut v = Verdict::default();
        let boot = local_time < self.build_epoch;
        v.bootstrap = boot;
        v.consensus = self.consensus(local_time, up);
        let c = v.consensus;

        if !c.valid {
            v.kind = VerdictType::Abstain;
            v.reason = Reason::NoData;
            return v;
        }
        let hold = |v: &mut Verdict, r: Reason| {
            v.kind = VerdictType::None;
            v.reason = r;
        };
        let rate_limited =
            self.stepped_once && up.wrapping_sub(self.last_step_uptime) < STEP_INTERVAL_SECS;

        if boot {
            if c.votes_for < BOOTSTRAP_QUORUM {
                v.kind = VerdictType::Abstain;
                v.reason = Reason::NoQuorum;
                return v;
            }
            // Step to the cluster's low edge: from below, every later refinement is a forward
            // step, which is always monotonicity-safe.
            // Never past the build time plus two years (embermesh hardening): a far-future
            // cluster cannot drag the clock further.
            let limit = i64::from(self.build_epoch) + BOOTSTRAP_MAX_AHEAD_SECS;
            let delta = (c.mid - i64::from(RADIUS_BASE_SECS)).min(limit - i64::from(local_time));
            if delta < STEP_TRIGGER_SECS {
                hold(&mut v, Reason::InBand);
            } else if self.is_suppressed(up) {
                hold(&mut v, Reason::Suppressed); // suppression gates bootstrap too
            } else if rate_limited {
                hold(&mut v, Reason::RateLimited);
            } else {
                v.kind = VerdictType::Step;
                v.delta = delta; // bootstrap is exempt from the one-hour cap, not from the ceiling
            }
            return v;
        }

        if c.eligible < QUORUM {
            v.kind = VerdictType::Abstain;
            v.reason = Reason::NoQuorum;
            return v;
        }
        if i32::from(c.votes_for) * 2 <= i32::from(c.eligible) {
            v.kind = VerdictType::Abstain;
            v.reason = Reason::NoMajority;
            return v;
        }
        let mag = c.mid.abs();
        if mag < STEP_TRIGGER_SECS {
            hold(&mut v, Reason::InBand);
            return v;
        }
        if self.is_suppressed(up) {
            hold(&mut v, Reason::Suppressed);
            return v;
        }
        if rate_limited {
            hold(&mut v, Reason::RateLimited);
            return v;
        }
        if self.pedigree {
            // Physics veto: after a trusted sync and continuous uptime since, a real crystal
            // cannot have drifted further than 300 ppm allows.
            let envelope = (i64::from(up.wrapping_sub(self.pedigree_uptime)) * PEDIGREE_PPM)
                / 1_000_000
                + PEDIGREE_BASE_SECS;
            if mag > envelope {
                v.kind = VerdictType::Abstain;
                v.reason = Reason::Pedigree;
                return v;
            }
        }
        v.kind = VerdictType::Step;
        v.delta = c.mid.clamp(-STEP_CAP_SECS, STEP_CAP_SECS);
        v
    }

    /// Paced evaluation (`tick`): the first call arms the timer, later calls do nothing until
    /// it is due.
    fn tick(&mut self, local_time: u32, up: u32) -> Verdict {
        if self.next_eval_uptime == 0 || up < self.next_eval_uptime {
            if self.next_eval_uptime == 0 {
                self.next_eval_uptime = up.wrapping_add(EVAL_INTERVAL_SECS);
            }
            return Verdict::default();
        }
        self.next_eval_uptime = up.wrapping_add(EVAL_INTERVAL_SECS);
        self.evals += 1;
        let v = self.evaluate_now(local_time, up);
        if v.kind == VerdictType::Abstain {
            self.abstains += 1;
        }
        v
    }

    /// Runs one paced evaluation (`runTick`). It evaluates at most every 15 minutes and does
    /// nothing in between. The caller gates on its own enable pref. `wall_secs` is the wall
    /// clock now; when the outcome carries a new time the caller sets it and shifts its
    /// bookkeeping by [`last_step_delta`](Self::last_step_delta).
    pub fn run_tick(&mut self, now_ms: u32, wall_secs: u32) -> TimeSyncOutcome {
        let up = self.touch(now_ms);
        self.run_tick_at(up, wall_secs)
    }

    fn run_tick_at(&mut self, up: u32, wall_secs: u32) -> TimeSyncOutcome {
        let v = self.tick(wall_secs, up);
        if v.kind != VerdictType::Step {
            return TimeSyncOutcome::default();
        }
        if self.forward_only && v.delta < 0 {
            // Post timestamps feed client ordering and peers keep per-sender replay
            // high-water marks for our messages: report, never apply.
            self.backward_skips += 1;
            return TimeSyncOutcome::default();
        }
        let nt = i64::from(wall_secs) + v.delta;
        if nt <= 0 || nt > i64::from(u32::MAX) {
            // Would wrap the clock: only reachable with a garbage bootstrap cluster.
            return TimeSyncOutcome::default();
        }
        self.last_step_uptime = up;
        self.stepped_once = true;
        self.steps += 1;
        if v.bootstrap {
            self.bootstrap_steps += 1;
        }
        self.last_step_delta = v.delta;
        TimeSyncOutcome {
            new_time: Some(nt as u32), // checked above
        }
    }

    /// Milliseconds until [`run_tick`](Self::run_tick) would next evaluate (`msUntilNextEval`);
    /// 0 when it is due or not yet armed. A role includes it in its next deadline only while
    /// its enable pref is on.
    pub fn ms_until_next_eval(&self, now_ms: u32) -> u32 {
        let up = self.peek(now_ms);
        if self.next_eval_uptime == 0 || up >= self.next_eval_uptime {
            0
        } else {
            (self.next_eval_uptime - up).saturating_mul(1000)
        }
    }

    // ---- status -------------------------------------------------------------------------

    /// The `get meshtimesync` text (`formatStatus`): a summary, then as many per-sender entries
    /// as fit, written into `out` (at most `out.len() - 1` bytes, as `snprintf` with that cap).
    /// Returns the length. `wall_secs` is the wall clock now.
    pub fn format_status(
        &self,
        now_ms: u32,
        wall_secs: u32,
        enabled: bool,
        out: &mut [u8],
    ) -> usize {
        self.format_status_at(self.peek(now_ms), wall_secs, enabled, out)
    }

    fn format_status_at(&self, up: u32, wall_secs: u32, enabled: bool, out: &mut [u8]) -> usize {
        if out.is_empty() {
            return 0;
        }
        let cap = out.len() - 1;
        let mut w = Bounded {
            buf: &mut out[..cap],
            pos: 0,
            full: false,
        };
        self.write_status(&mut w, up, wall_secs, enabled);
        w.pos
    }

    /// Writes the status; false when the buffer ran out.
    fn write_status(&self, w: &mut Bounded<'_>, up: u32, wall: u32, enabled: bool) -> bool {
        let v = self.evaluate_now(wall, up);
        let c = &v.consensus;

        let _ = write!(
            w,
            "{}{} eligible={} votes={}/{} skew={:+}s r={}s -> ",
            if enabled { "on" } else { "off" },
            if enabled { "" } else { " (dry-run)" },
            c.eligible,
            c.votes_for,
            c.votes_against,
            if c.valid { clampl(c.mid) } else { 0 },
            if c.valid { i64::from(c.radius) } else { 0 },
        );
        match v.kind {
            VerdictType::Step => {
                // Steps the policy would refuse are annotated, so the dry run never claims a
                // step that will not happen.
                let note = if self.forward_only && v.delta < 0 {
                    " (skipped: forward-only)"
                } else {
                    ""
                };
                let _ = write!(
                    w,
                    "step{:+}{}{}",
                    clampl(v.delta),
                    if v.bootstrap { " (bootstrap)" } else { "" },
                    note
                );
            }
            VerdictType::None if v.reason == Reason::InBand => {
                let _ = w.write_str(if c.mid.abs() <= DEAD_BAND_SECS {
                    "ok"
                } else {
                    "in-band"
                });
            }
            VerdictType::None => {
                let _ = write!(w, "hold ({})", v.reason.text());
            }
            VerdictType::Abstain => {
                let _ = write!(w, "abstain ({})", v.reason.text());
            }
        }
        if w.full {
            return false;
        }
        if self.steps > 0 {
            let _ = write!(
                w,
                "; steps={} boot={} last={:+}s",
                self.steps,
                self.bootstrap_steps,
                clampl(self.last_step_delta)
            );
        }
        if self.backward_skips > 0 {
            let _ = write!(w, " backskip={}", self.backward_skips);
        }
        if self.is_suppressed(up) {
            let _ = write!(w, " sup={}h", self.suppress_remaining(up) / 3600);
        }
        let _ = write!(w, " evals={} abst={}", self.evals, self.abstains);
        if w.full {
            return false;
        }

        // The evidence table: entries that count toward the verdict first, so a size-capped
        // reply does not run out on still-building entries while hiding the ones that explain
        // the verdict.
        let total = self.slots.iter().filter(|s| s.used).count();
        let mut printed = 0usize;
        for pass in 0..2 {
            if printed >= total {
                break;
            }
            for s in self.slots.iter().filter(|s| s.used) {
                let participates = Self::eligible(s, up);
                if participates != (pass == 0) {
                    continue;
                }
                let mark = w.pos;
                let _ = write!(
                    w,
                    "\r\n {:02x}{:02x} h{} n{} {:+}s{}",
                    s.prefix[0],
                    s.prefix[1],
                    s.hops,
                    s.count.min(99),
                    clampl(Self::skew(s, wall, up)),
                    if participates { " E" } else { "" }
                );
                if w.full {
                    w.pos = mark; // drop the partial entry
                    let more = total - printed;
                    let mut tail = TailBuf::new();
                    let _ = write!(tail, "\r\n +{more} more");
                    // The tail goes in only if it fits whole.
                    if tail.len() <= w.buf.len() - w.pos {
                        w.buf[w.pos..w.pos + tail.len()].copy_from_slice(tail.bytes());
                        w.pos += tail.len();
                    }
                    return false;
                }
                printed += 1;
            }
        }
        true
    }
}

/// A byte buffer that stops accepting at its end and remembers that it ran out (`snprintf`).
struct Bounded<'a> {
    buf: &'a mut [u8],
    pos: usize,
    full: bool,
}

impl fmt::Write for Bounded<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = self.buf.len() - self.pos;
        let n = s.len().min(room);
        self.buf[self.pos..self.pos + n].copy_from_slice(&s.as_bytes()[..n]);
        self.pos += n;
        if n < s.len() {
            self.full = true;
        }
        Ok(())
    }
}

/// The 24-byte buffer of the "+N more" tail (`char tail[24]`).
struct TailBuf {
    buf: [u8; 23],
    len: usize,
}

impl TailBuf {
    const fn new() -> Self {
        Self {
            buf: [0; 23],
            len: 0,
        }
    }
    fn len(&self) -> usize {
        self.len
    }
    fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl fmt::Write for TailBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! ZephCore's `UNIT-SYNC-001..014` (`tests/unit/timesync_tests.cpp`), with the same IDs,
    //! sequences and values. The test clock and uptime are driven by hand as there.

    extern crate std;
    use std::string::String;
    use std::vec::Vec;

    use super::*;

    const EPOCH: u32 = 1_000_000;

    fn key(id: u32) -> [u8; 32] {
        let mut k = [0u8; 32];
        k[0] = (id & 255) as u8;
        k[1] = (id >> 8) as u8;
        k
    }

    struct Fixture {
        sync: MeshTimeSync,
        now: u32,
        sets: u32,
        saved: Vec<u32>,
    }

    impl Fixture {
        fn new(build: u32, forward: bool) -> Self {
            let mut f = Self {
                sync: MeshTimeSync::new(forward).with_build_epoch(build),
                now: EPOCH + 100,
                sets: 0,
                saved: Vec::new(),
            };
            // Arms the first evaluation at uptime 1000.
            assert!(!f.run(100));
            f
        }

        /// `runTick(clock)` at uptime `up` with the clock as it is.
        fn run(&mut self, up: u32) -> bool {
            match self.sync.run_tick_at(up, self.now).new_time {
                Some(t) => {
                    self.now = t;
                    self.sets += 1;
                    self.saved.push(t);
                    true
                }
                None => false,
            }
        }

        fn advert(&mut self, id: u32, skew: i32, up: u32, hops: u8) {
            let ts = (i64::from(EPOCH) + i64::from(up) + i64::from(skew)) as u32;
            self.sync.on_advert_heard(&key(id), ts, hops, up);
        }

        fn group(&mut self, count: u32, skew: i32, first: u32, second: u32, id_base: u32) {
            for i in 0..count {
                self.advert(id_base + i, skew, first, 0);
                self.advert(id_base + i, skew, second, 0);
            }
        }

        fn g(&mut self, count: u32, skew: i32) {
            self.group(count, skew, 100, 3700, 1);
        }

        fn evaluate(&mut self, up: u32) -> bool {
            self.now = EPOCH + up;
            self.run(up)
        }

        fn status(&self, up: u32, enabled: bool) -> String {
            let mut out = [0u8; 4096];
            let n = self
                .sync
                .format_status_at(up, EPOCH + up, enabled, &mut out);
            assert_eq!(n, out.iter().position(|&b| b == 0).unwrap_or(out.len()));
            String::from_utf8(out[..n].to_vec()).expect("ascii")
        }
    }

    #[test]
    fn unit_sync_001_pacing_and_empty_evidence() {
        let mut f = Fixture::new(0, false);
        assert_eq!(f.sync.ms_until_next_eval_at(100), 900_000);
        assert!(!f.evaluate(999));
        assert_eq!(f.sync.ms_until_next_eval_at(999), 1000);
        assert!(!f.evaluate(1000));
        assert_eq!(f.sync.ms_until_next_eval_at(1000), 900_000);
        assert!(f.status(1000, true).contains("no-data"));
        assert!(f.sets == 0 && f.saved.is_empty());
    }

    #[test]
    fn unit_sync_002_normal_quorum_needs_six_tenured_senders_and_two_adverts() {
        for count in [5u32, 6] {
            let mut f = Fixture::new(0, false);
            f.g(count, 1000);
            assert_eq!(f.evaluate(3700), count == 6);
            assert_eq!(f.sets, if count == 6 { 1 } else { 0 });
        }
        for now in [3699u32, 3700] {
            let mut f = Fixture::new(0, false);
            f.group(6, 1000, 100, 200, 1);
            assert_eq!(f.evaluate(now), now == 3700);
        }
        let mut f = Fixture::new(0, false);
        for i in 1..=6 {
            f.advert(i, 1000, 100, 0);
        }
        // Elapsed tenure alone does not establish consistency.
        assert!(!f.evaluate(3700));
    }

    #[test]
    fn unit_sync_003_step_threshold_and_caps() {
        for skew in [-5000i32, -600, -599, 599, 600, 5000] {
            let mut f = Fixture::new(0, false);
            f.g(6, skew);
            let expected = skew <= -600 || skew >= 600;
            assert_eq!(f.evaluate(3700), expected, "skew {skew}");
            if expected {
                let delta = skew.clamp(-3600, 3600);
                assert_eq!(f.sync.last_step_delta(), i64::from(delta));
                assert_eq!(f.now, (i64::from(EPOCH) + 3700 + i64::from(delta)) as u32);
                assert_eq!(f.saved, [f.now]);
            } else {
                assert!(f.saved.is_empty());
            }
        }
    }

    #[test]
    fn unit_sync_004_split_vote_abstains_and_majority_defeats_outliers() {
        for majority in [3u32, 4] {
            let mut f = Fixture::new(0, false);
            f.g(majority, 1000);
            f.group(6 - majority, -2000, 100, 3700, 20);
            assert_eq!(f.evaluate(3700), majority == 4);
            if majority == 4 {
                assert_eq!(f.sync.last_step_delta(), 1000);
            } else {
                assert!(f.status(3700, true).contains("no-majority"));
            }
        }
    }

    #[test]
    fn unit_sync_005_forward_only_reports_but_never_applies_backward() {
        let mut f = Fixture::new(0, true);
        f.g(6, -1000);
        assert!(!f.evaluate(3700));
        assert!(f.sets == 0 && f.saved.is_empty());
        assert!(f.status(3700, true).contains("skipped: forward-only"));
        assert_eq!(f.sync.last_step_delta(), 0);
        assert_eq!(f.sync.backward_skips, 1);
    }

    #[test]
    fn unit_sync_006_bootstrap_needs_three_tenured_peers_and_bypasses_the_hour_cap() {
        // Embermesh hardening: bootstrap votes need the normal tenure (an hour and two adverts).
        for count in [2u32, 3] {
            let mut f = Fixture::new(EPOCH, false);
            f.group(count, 0, 100, 3700, 1);
            f.now = 0;
            assert_eq!(f.run(3700), count == 3);
            if count == 3 {
                assert_eq!(f.now, EPOCH + 3700 - 150, "far beyond the one-hour cap");
            } else {
                assert!(f.saved.is_empty());
            }
        }
        let mut f = Fixture::new(EPOCH, false);
        f.sync.suppress_for_test(100);
        f.group(3, 0, 100, 3700, 1);
        f.now = 0;
        assert!(!f.run(3700) && f.saved.is_empty());
    }

    #[test]
    fn fresh_sybil_adverts_do_not_step_a_dead_clock() {
        // ZephCore stepped at once on three fresh senders; now neither one nor two adverts nor
        // an hour of silence is tenure.
        let mut f = Fixture::new(EPOCH, false);
        for i in 1..=3 {
            f.advert(i, 0, 100, 0);
            f.advert(i, 0, 200, 0);
        }
        f.now = 0;
        assert!(!f.run(1000), "two adverts a minute apart");
        assert_eq!(f.sets, 0);
        let mut g = Fixture::new(EPOCH, false);
        for i in 1..=3 {
            g.advert(i, 0, 100, 0);
        }
        g.now = 0;
        assert!(!g.run(5000), "one advert each, however long ago");
        assert_eq!(g.sets, 0);
    }

    #[test]
    fn bootstrap_never_steps_past_the_build_time_plus_two_years() {
        let year = 365 * 24 * 3600u32;
        let limit = EPOCH + 2 * year; // 730 days
        let mut f = Fixture::new(EPOCH, false);
        // Three tenured senders whose clocks are five years ahead.
        for i in 1..=3 {
            let ts_first = EPOCH + 5 * year;
            f.sync.on_advert_heard(&key(i), ts_first, 0, 100);
            f.sync.on_advert_heard(&key(i), ts_first + 3600, 0, 3700);
        }
        f.now = 0;
        assert!(f.run(3700));
        assert_eq!(f.now, limit, "clamped at build + 730 days");
        // Already at the ceiling: a further bootstrap step is refused (the clock is not below
        // the build time any more, so this is normal mode: capped to an hour, pedigree-free).
        assert!(f.now >= EPOCH);
        // An honest cluster two weeks ahead of a dead clock still converges, once tenured.
        let mut g = Fixture::new(EPOCH, false);
        g.group(3, 0, 100, 3700, 1);
        g.now = 12_345;
        assert!(g.run(3700));
        assert_eq!(g.now, EPOCH + 3700 - 150);
    }

    #[test]
    fn unit_sync_007_suppression_expires_exactly_at_seven_days() {
        // `noteGPSSync` is `noteManualSync`: one function here.
        for _gps in [false, true] {
            for elapsed in [604_799u32, 604_800] {
                let mut f = Fixture::new(0, false);
                f.sync.suppress_for_test(100);
                let now = 100 + elapsed;
                f.group(6, 700, now - 3600, now, 1); // fresh tenured evidence at expiry
                assert_eq!(f.evaluate(now), elapsed == 604_800);
                if elapsed < 604_800 {
                    assert!(f.status(now, true).contains("suppressed"));
                }
            }
        }
        let mut f = Fixture::new(0, false);
        f.sync.suppress_for_test(100);
        f.sync.suppress_for_test(600_000);
        f.group(6, 700, 601_300, 604_900, 1);
        assert!(!f.evaluate(604_900));
    }

    #[test]
    fn unit_sync_008_drift_envelope_rejects_implausible_consensus() {
        // floor(7 days * 300 ppm) + 600 = 781 seconds
        for skew in [781i32, 782] {
            let mut f = Fixture::new(0, false);
            f.sync.suppress_for_test(100);
            f.group(6, skew, 601_300, 604_900, 1);
            assert_eq!(f.evaluate(604_900), skew == 781);
            if skew == 782 {
                assert!(f.status(604_900, true).contains("pedigree-veto"));
            }
        }
    }

    #[test]
    fn unit_sync_009_steps_are_rate_limited_for_six_hours() {
        for elapsed in [21_599u32, 21_600] {
            let mut f = Fixture::new(0, false);
            f.g(6, 5000);
            assert!(f.evaluate(3700)); // the cap leaves 1400 s to correct
            let now = 3700 + elapsed;
            f.now = EPOCH + now + 3600;
            assert_eq!(f.run(now), elapsed == 21_600);
            assert_eq!(f.sets, if elapsed == 21_600 { 2 } else { 1 });
            if elapsed == 21_600 {
                assert_eq!(f.sync.last_step_delta(), 1400);
            }
        }
    }

    #[test]
    fn unit_sync_010_hop_limit_dedup_and_eight_byte_identity() {
        let mut f = Fixture::new(0, false);
        let pubk = key(1);
        f.advert(1, 1000, 100, 4);
        assert!(f.sync.would_accept(&pubk, EPOCH + 1100));
        f.advert(1, 1000, 100, 3);
        assert!(!f.sync.would_accept(&pubk, EPOCH + 1100));
        assert!(!f.sync.would_accept(&pubk, EPOCH + 1099));
        assert!(f.sync.would_accept(&pubk, EPOCH + 1101));
        let mut separate = pubk;
        separate[7] = 1;
        assert!(f.sync.would_accept(&separate, EPOCH + 1100));
        let mut separate = pubk;
        separate[8] = 1;
        // The table key is exactly 8 bytes.
        assert!(!f.sync.would_accept(&separate, EPOCH + 1100));
        f.group(5, 1000, 100, 3700, 2);
        f.advert(1, 1000, 100, 3); // a duplicate cannot earn the second advert
        assert!(!f.evaluate(3700));
    }

    #[test]
    fn unit_sync_011_stale_samples_expire_and_inconsistent_senders_re_earn_tenure() {
        for age in [432_000u32, 432_001] {
            let mut f = Fixture::new(0, false);
            f.g(6, 1000);
            assert_eq!(f.evaluate(3700 + age), age == 432_000);
        }
        let mut f = Fixture::new(0, false);
        f.g(6, 1000);
        f.advert(1, 2000, 3800, 0); // the timestamp jumped an extra 1000 seconds
        assert!(!f.evaluate(3800));
        assert!(f.status(3800, true).contains("no-quorum"));
        f.advert(1, 1000, 7500, 0); // inconsistent again: still cannot vote
        assert!(!f.evaluate(7500));
    }

    #[test]
    fn unit_sync_012_full_table_protects_mature_and_equally_close_senders() {
        let mut f = Fixture::new(0, false);
        for i in 1..=32 {
            f.advert(i, 0, 100, 3);
        }
        let stranger = key(99);
        f.advert(99, 0, 101, 3);
        assert!(f.sync.would_accept(&stranger, EPOCH + 101));
        f.advert(99, 0, 102, 0);
        assert!(!f.sync.would_accept(&stranger, EPOCH + 102));
        let evicted = key(1);
        assert!(f.sync.would_accept(&evicted, EPOCH + 100));

        let mut mature = Fixture::new(0, false);
        for i in 1..=32 {
            mature.advert(i, 0, 100, 3);
            mature.advert(i, 0, 3700, 3);
        }
        mature.advert(99, 0, 3701, 0);
        assert!(mature.sync.would_accept(&stranger, EPOCH + 3701));
        mature.advert(99, 0, 3700 + 86_401, 0);
        assert!(!mature.sync.would_accept(&stranger, EPOCH + 3700 + 86_401));
    }

    #[test]
    fn unit_sync_013_status_respects_every_buffer_capacity_including_zero() {
        let mut f = Fixture::new(0, false);
        f.g(6, 1000);
        for capacity in 0..=256usize {
            let mut out = std::vec![b'#'; capacity + 2];
            let written =
                f.sync
                    .format_status_at(3700, EPOCH + 3700, true, &mut out[1..1 + capacity]);
            assert!(
                out[0] == b'#' && out[capacity + 1] == b'#',
                "cap {capacity}"
            );
            assert!(written <= capacity.saturating_sub(1), "cap {capacity}");
        }
        assert!(f.status(3700, false).starts_with("off (dry-run)"));
        assert!(f.sets == 0 && f.saved.is_empty());
    }

    #[test]
    fn unit_sync_014_reset_discards_evidence_suppression_counters_and_scheduling() {
        let mut f = Fixture::new(0, false);
        f.g(6, 1000);
        assert!(f.evaluate(3700));
        f.sync.suppress_for_test(3700);
        f.sync.reset(0, false);
        assert_eq!(f.sync.last_step_delta(), 0);
        assert_eq!(f.sync.ms_until_next_eval_at(3700), 0);
        assert!(f.sync.would_accept(&key(1), EPOCH + 1100));
        assert!(f.status(3700, true).contains("no-data"));
        assert!(f.status(3700, true).contains("evals=0"));
        f.group(6, 1000, 3800, 7400, 1);
        assert!(!f.evaluate(7400)); // re-arm pacing
        assert!(f.evaluate(8300)); // the old suppression is gone
    }

    // ---- beyond the catalog -----------------------------------------------------------

    impl MeshTimeSync {
        fn ms_until_next_eval_at(&self, up: u32) -> u32 {
            if self.next_eval_uptime == 0 || up >= self.next_eval_uptime {
                0
            } else {
                (self.next_eval_uptime - up) * 1000
            }
        }

        /// `noteManualSync(up)` at an exact uptime.
        fn suppress_for_test(&mut self, up: u32) {
            self.suppress_uptime = up;
            self.suppressed = true;
            self.pedigree_uptime = up;
            self.pedigree = true;
        }
    }

    #[test]
    fn new_false_is_all_zero_and_small() {
        // `Default` is zero field by field, so equality means every field of the const blank is
        // zero (em-host's `blank_zero` test checks the bytes of the whole role).
        const Z: MeshTimeSync = MeshTimeSync::new(false);
        assert_eq!(Z, MeshTimeSync::default());
        assert!(core::mem::size_of::<MeshTimeSync>() < 1024);
        assert!(MeshTimeSync::new(true).forward_only());
        assert!(!Z.forward_only());
        assert_eq!(MeshTimeSync::new(false).with_build_epoch(7).build_epoch, 7);
    }

    #[test]
    fn uptime_follows_the_wrapping_millisecond_clock() {
        let mut s = MeshTimeSync::new(false);
        assert_eq!(s.touch(1500), 1);
        assert_eq!(s.touch(1999), 1);
        assert_eq!(s.touch(2000), 2);
        assert_eq!(s.touch(2999), 2);
        assert_eq!(s.touch(3000), 3);
        // Across the 32-bit wrap.
        let mut s = MeshTimeSync::new(false);
        s.touch(u32::MAX - 500);
        let before = s.uptime_secs;
        assert_eq!(s.touch(1500), before + 2);
    }

    #[test]
    fn ms_until_next_eval_uses_the_millisecond_clock() {
        let mut s = MeshTimeSync::new(false);
        assert_eq!(s.ms_until_next_eval(5000), 0, "unarmed");
        s.run_tick(100_000, EPOCH);
        assert_eq!(s.ms_until_next_eval(100_000), 900_000);
        assert_eq!(s.ms_until_next_eval(100_000 + 899_000), 1000);
        assert_eq!(s.ms_until_next_eval(100_000 + 900_000), 0);
    }

    #[test]
    fn status_lists_participants_first_and_truncates_with_a_tail() {
        let mut f = Fixture::new(0, false);
        f.g(6, 1000);
        f.group(2, 1000, 3000, 3700, 40); // two young senders
        let full = f.status(3700, true);
        assert!(
            full.starts_with("on eligible=6 votes=6/0 skew=+1000s r=150s -> step+1000 evals=0"),
            "{full}"
        );
        let entries: Vec<&str> = full.split("\r\n").skip(1).collect();
        assert_eq!(entries.len(), 8);
        assert!(
            entries[..6].iter().all(|e| e.ends_with(" E")),
            "{entries:?}"
        );
        assert!(
            entries[6..].iter().all(|e| !e.ends_with(" E")),
            "{entries:?}"
        );
        assert_eq!(entries[0], " 0100 h0 n2 +1000s E");
        // A short buffer drops the partial entry and says how many are hidden.
        let mut out = [0u8; 130];
        let n = f.sync.format_status_at(3700, EPOCH + 3700, true, &mut out);
        let s = core::str::from_utf8(&out[..n]).expect("ascii");
        assert!(s.ends_with("\r\n +6 more"), "{s:?}");
        assert!(n < 130);
    }

    #[test]
    fn status_shows_ok_in_band_and_hold() {
        let mut f = Fixture::new(0, false);
        f.g(6, 100);
        assert!(f.status(3700, true).contains("-> ok"));
        let mut f = Fixture::new(0, false);
        f.g(6, 400);
        assert!(f.status(3700, true).contains("-> in-band"));
        let mut f = Fixture::new(0, false);
        f.sync.suppress_for_test(100);
        f.g(6, 1000);
        let s = f.status(3700, true);
        assert!(
            s.contains("hold (suppressed)") && s.contains(" sup=167h"),
            "{s}"
        );
    }

    #[test]
    fn a_step_that_would_wrap_the_clock_is_refused() {
        // A bootstrap cluster far ahead of a clock near the 32-bit ceiling.
        let mut f = Fixture::new(u32::MAX, false);
        for i in 1..=3 {
            let ts = u32::MAX - 100;
            f.sync.on_advert_heard(&key(i), ts, 0, 100);
            f.sync.on_advert_heard(&key(i), ts + 1, 0, 3700);
        }
        f.now = u32::MAX - 200;
        assert!(!f.run(3700), "the clock would wrap");
        assert_eq!(f.sync.steps, 0);
    }

    #[test]
    fn the_mesh_corroborates_a_time_it_agrees_with() {
        let mut f = Fixture::new(EPOCH, false);
        assert!(
            !f.sync.corroborates_at(4000, EPOCH + 4000, 86_400),
            "no votes yet"
        );
        f.g(6, 0);
        let up = 4000;
        // Six tenured senders that agree with EPOCH + uptime.
        assert!(f.sync.corroborates_at(up, EPOCH + up, 86_400));
        assert!(f.sync.corroborates_at(up, EPOCH + up + 80_000, 86_400));
        assert!(!f.sync.corroborates_at(up, EPOCH + up + 200_000, 86_400));
        assert!(!f.sync.corroborates_at(up, EPOCH + up - 200_000, 86_400));
        assert_eq!(f.sync.build_epoch(), EPOCH);
        // Five are not a quorum.
        let mut f = Fixture::new(EPOCH, false);
        f.g(5, 0);
        assert!(!f.sync.corroborates_at(up, EPOCH + up, 86_400));
    }

    /// Six senders that agree, plus seven tenured ones scattered in groups smaller than six,
    /// all with three adverts over more than 6 h. They come in two waves, as at most
    /// [`YOUNG_SLOTS_MAX`] senders short of that tenure are admitted.
    fn minority_fixture() -> Fixture {
        let mut f = Fixture::new(EPOCH, false);
        for (ids, skew, ups) in [
            (1..=6, 0, [100, 10_000, 21_700]),
            (7..=8, 5_000, [100, 10_000, 21_700]),
            (9..=9, 5_000, [21_701, 32_000, 43_400]),
            (10..=11, -5_000, [21_701, 32_000, 43_400]),
            (12..=13, 20_000, [21_701, 32_000, 43_400]),
        ] {
            for id in ids {
                for up in ups {
                    f.advert(id, skew, up, 0);
                }
            }
        }
        f
    }

    #[test]
    fn a_minority_cluster_does_not_corroborate() {
        let f = minority_fixture();
        let up = 43_500;
        // The six agree with EPOCH + up and form the largest cluster, but 13 senders are
        // eligible: six are no majority.
        let c = f.sync.consensus(EPOCH + up, up);
        assert_eq!((c.eligible, c.votes_for), (13, 6));
        assert!(c.mid.abs() <= 600, "{}", c.mid);
        assert!(!f.sync.corroborates_at(up, EPOCH + up, 600));
        assert!(!f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
    }

    #[test]
    fn a_long_tenured_majority_vouches_for_a_gps_time() {
        let mut f = Fixture::new(EPOCH, false);
        for id in 1..=6 {
            for up in [100, 10_000, 21_700] {
                f.advert(id, 0, up, 0);
            }
        }
        // One dissenter does not break the majority.
        for up in [100, 10_000, 21_700] {
            f.advert(7, 50_000, up, 0);
        }
        let up = 21_800;
        assert!(f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
        assert!(f.sync.vouches_for_gps_at(up, EPOCH + up + 590, 600));
        assert!(!f.sync.vouches_for_gps_at(up, EPOCH + up + 3_600, 600));
        // Through the millisecond clock as well.
        f.sync.touch(up * 1000);
        assert!(f.sync.vouches_for_gps(up * 1000, EPOCH + up, 600));
    }

    #[test]
    fn fresh_senders_corroborate_but_do_not_vouch_for_a_gps_time() {
        // Six fresh keys with the normal hour of tenure (a Sybil after a reboot emptied the
        // table): they corroborate for the uplink, but do not vouch for a GPS time.
        let mut f = Fixture::new(EPOCH, false);
        f.g(6, 0);
        let up = 3_800;
        assert!(f.sync.corroborates_at(up, EPOCH + up, 600));
        assert!(!f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
        // Kept up for 6 h, two adverts are still too few.
        let mut f = Fixture::new(EPOCH, false);
        f.group(6, 0, 100, 21_700, 1);
        let up = 21_800;
        assert!(f.sync.corroborates_at(up, EPOCH + up, 600));
        assert!(!f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
        // Three adverts in an hour are too short a tenure.
        let mut f = Fixture::new(EPOCH, false);
        for id in 1..=6 {
            for up in [100, 2_000, 3_700] {
                f.advert(id, 0, up, 0);
            }
        }
        let up = 3_800;
        assert!(!f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
        // The third advert past the 6 h mark makes them count.
        for id in 1..=6 {
            f.advert(id, 0, 21_700, 0);
        }
        let up = 21_800;
        assert!(f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
    }

    #[test]
    fn a_gps_time_past_the_bootstrap_ceiling_is_never_vouched_for() {
        let ceiling = EPOCH + BOOTSTRAP_MAX_AHEAD_SECS as u32;
        let up = 21_800;
        // A long-tenured mesh that agrees with a time just at the ceiling vouches...
        let at = (ceiling - EPOCH - up) as i32;
        let mut f = Fixture::new(EPOCH, false);
        for id in 1..=6 {
            for u in [100, 10_000, 21_700] {
                f.advert(id, at, u, 0);
            }
        }
        assert!(f.sync.vouches_for_gps_at(up, ceiling, 600));
        // ...but one a second past it does not, however many agree.
        let mut f = Fixture::new(EPOCH, false);
        for id in 1..=6 {
            for u in [100, 10_000, 21_700] {
                f.advert(id, at + 1, u, 0);
            }
        }
        assert!(f.sync.corroborates_at(up, ceiling + 1, 600));
        assert!(!f.sync.vouches_for_gps_at(up, ceiling + 1, 600));
    }

    fn in_table(f: &Fixture, id: u32) -> bool {
        f.sync.find(&key(id)).is_some()
    }

    fn used(f: &Fixture) -> usize {
        f.sync.slots.iter().filter(|s| s.used).count()
    }

    #[test]
    fn senders_short_of_the_vouch_tenure_hold_at_most_eight_slots() {
        let mut f = Fixture::new(EPOCH, false);
        for id in 1..=32 {
            f.advert(id, 0, 100, 0);
        }
        assert_eq!(used(&f), YOUNG_SLOTS_MAX);
        // Free slots are left, but not for another fresh key, at any distance.
        f.advert(40, 0, 101, 0);
        f.advert(41, 0, 101, 3);
        assert!(!in_table(&f, 40) && !in_table(&f, 41));
        // Once the first ones earn the vouch tenure, newcomers fill the free slots again.
        for id in 1..=8 {
            f.advert(id, 0, 10_000, 0);
            f.advert(id, 0, 21_700, 0);
        }
        f.advert(40, 0, 21_701, 0);
        assert!(in_table(&f, 40));
        assert_eq!(used(&f), YOUNG_SLOTS_MAX + 1);
    }

    #[test]
    fn expired_senders_short_of_the_vouch_tenure_give_their_slots_back() {
        // Eight direct neighbours advertise once and go: they fill the young slots.
        let mut f = Fixture::new(EPOCH, false);
        for id in 1..=8 {
            f.advert(id, 0, 100, 0);
        }
        // One of them is still heard, the others stay silent.
        f.advert(8, 0, 100 + MAX_SAMPLE_AGE_SECS, 0);
        // While their samples still vote, an equally close newcomer is turned away.
        f.advert(40, 0, 100 + MAX_SAMPLE_AGE_SECS, 0);
        assert!(!in_table(&f, 40));
        assert_eq!(used(&f), YOUNG_SLOTS_MAX);
        // Once they expire, their slots come back and the newcomer is admitted; the live one
        // stays.
        f.advert(41, 0, 101 + MAX_SAMPLE_AGE_SECS, 0);
        assert!(in_table(&f, 41) && in_table(&f, 8));
        assert!((1..=7).all(|id| !in_table(&f, id)));
        assert_eq!(used(&f), 2);
        // A sender with the vouch tenure is kept, however long it is silent.
        let mut f = Fixture::new(EPOCH, false);
        for up in [100, 10_000, 21_700] {
            f.advert(1, 0, up, 0);
        }
        f.advert(2, 0, 21_701 + MAX_SAMPLE_AGE_SECS, 0);
        assert!(in_table(&f, 1) && in_table(&f, 2));
    }

    #[test]
    fn a_newcomer_never_displaces_an_entry_as_close_as_it() {
        // 24 senders with the vouch tenure (three waves of eight) and eight fresh ones: full.
        let mut f = Fixture::new(EPOCH, false);
        for wave in 0..3u32 {
            let base = 100 + wave * 21_601;
            for id in wave * 8 + 1..=wave * 8 + 8 {
                for up in [base, base + 10_000, base + 21_600] {
                    f.advert(id, 0, up, 2);
                }
            }
        }
        let up = 100 + 3 * 21_601;
        for id in 25..=32 {
            f.advert(id, 0, up, 2);
        }
        assert_eq!(used(&f), TABLE_SIZE);
        // As far as the fresh ones: no free slot, so it is not admitted.
        f.advert(50, 0, up + 1, 2);
        assert!(!in_table(&f, 50));
        assert!((25..=32).all(|id| in_table(&f, id)));
        // Closer than them: it displaces one of them, never a tenured sender.
        f.advert(51, 0, up + 2, 1);
        assert!(in_table(&f, 51));
        assert!((1..=24).all(|id| in_table(&f, id)));
        // With a free slot, an equally close newcomer takes it and displaces nobody.
        let mut f = Fixture::new(EPOCH, false);
        for id in 1..=3 {
            f.advert(id, 0, 100, 1);
        }
        f.advert(4, 0, 101, 1);
        assert!((1..=4).all(|id| in_table(&f, id)));
    }

    #[test]
    fn sybils_at_boot_cannot_crowd_out_honest_senders_or_vouch_a_spoofed_time() {
        let spoof = 5_000;
        let mut f = Fixture::new(EPOCH, false);
        // After a reboot: six honest neighbours, then 32 fresh keys, all heard direct (a closer
        // newcomer may still displace a farther fresh entry, as in ZephCore).
        for id in 1..=6 {
            f.advert(id, 0, 100, 0);
        }
        for id in 100..132 {
            f.advert(id, spoof, 110, 0);
        }
        assert!((1..=6).all(|id| in_table(&f, id)));
        assert_eq!(used(&f), YOUNG_SLOTS_MAX, "two of the 32 got in");
        // The spoofed GPS time is set; everyone keeps advertising, the Sybils with new keys too.
        f.sync.note_gps_unvouched_at(120, EPOCH + 120);
        for up in [10_000, 21_700] {
            for id in 1..=6 {
                f.advert(id, 0, up, 0);
            }
            for id in 100..164 {
                f.advert(id, spoof, up, 0);
            }
        }
        let up = 21_800;
        assert!((1..=6).all(|id| in_table(&f, id)), "honest senders kept");
        assert!(
            !f.sync
                .vouches_for_gps_at(up, EPOCH + up + spoof as u32, 600)
        );
        // The honest time is still vouched for.
        assert!(f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
    }

    #[test]
    fn senders_first_heard_after_the_gps_time_was_set_do_not_vouch() {
        let mut f = Fixture::new(EPOCH, false);
        f.sync.note_gps_unvouched_at(50, EPOCH + 50);
        for id in 1..=6 {
            for up in [100, 10_000, 21_700] {
                f.advert(id, 0, up, 0);
            }
        }
        let up = 21_800;
        assert!(!f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
        // The uplink's corroboration is unchanged.
        assert!(f.sync.corroborates_at(up, EPOCH + up, 600));
        // A later call keeps the first time.
        f.sync.note_gps_unvouched_at(21_750, EPOCH + 21_750);
        assert!(!f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
        // A sender whose tenure restarts after the set no longer counts either.
        let mut f = Fixture::new(EPOCH, false);
        for id in 1..=6 {
            for up in [100, 10_000, 21_700] {
                f.advert(id, 0, up, 0);
            }
        }
        f.sync.note_gps_unvouched_at(200, EPOCH + 200);
        assert!(f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
        f.advert(1, 9_000, 21_750, 0); // inconsistent: its tenure starts again
        assert!(!f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
        // A reset keeps the time unvouched, and none of the new table predates it.
        let mut f = Fixture::new(EPOCH, false);
        f.sync.note_gps_unvouched_at(200, EPOCH + 200);
        f.sync.reset(EPOCH, false);
        for id in 1..=6 {
            for up in [100, 10_000, 21_700] {
                f.advert(id, 0, up, 0);
            }
        }
        assert!(!f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
        f.sync.note_gps_vouched();
        assert!(f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
    }

    #[test]
    fn an_honest_mesh_heard_before_the_gps_time_vouches_for_it() {
        let mut f = Fixture::new(EPOCH, false);
        for id in 1..=6 {
            f.advert(id, 0, 100, 1);
        }
        f.sync.note_gps_unvouched_at(200, EPOCH + 200);
        for id in 1..=6 {
            f.advert(id, 0, 10_000, 1);
            f.advert(id, 0, 21_700, 1);
        }
        let up = 21_800;
        assert!(f.sync.vouches_for_gps_at(up, EPOCH + up, 600));
        assert!(f.sync.vouches_for_gps_at(up, EPOCH + up + 590, 600));
        assert!(!f.sync.vouches_for_gps_at(up, EPOCH + up + 3_600, 600));
    }

    #[test]
    fn the_advert_hold_ends_after_a_day_of_uptime() {
        let mut f = Fixture::new(EPOCH, false);
        assert!(!f.sync.advert_hold_released_at(100), "nothing held");
        f.sync.note_gps_unvouched_at(100, EPOCH + 100);
        assert!(!f.sync.advert_hold_released_at(100));
        assert!(
            !f.sync
                .advert_hold_released_at(100 + ADVERT_HOLD_MAX_SECS - 1)
        );
        assert!(f.sync.advert_hold_released_at(100 + ADVERT_HOLD_MAX_SECS));
        // Counted from the first time, not a later call.
        f.sync.note_gps_unvouched_at(50_000, EPOCH + 50_000);
        assert!(f.sync.advert_hold_released_at(100 + ADVERT_HOLD_MAX_SECS));
        // Vouched for: nothing is held, and a new unvouched time starts a new day.
        f.sync.note_gps_vouched();
        assert!(!f.sync.advert_hold_released_at(100 + ADVERT_HOLD_MAX_SECS));
        f.sync.note_gps_unvouched_at(90_000, EPOCH + 90_000);
        assert!(
            !f.sync
                .advert_hold_released_at(90_000 + ADVERT_HOLD_MAX_SECS - 1)
        );
    }

    #[test]
    fn a_mesh_step_the_clock_did_not_take_keeps_the_advert_hold() {
        // A step that agrees with the GPS time (as below), but the clock refused it: the
        // verdict alone ends nothing.
        let mut f = Fixture::new(EPOCH, false);
        f.sync.note_gps_unvouched_at(100, EPOCH + 100 + 1000);
        f.g(6, 1000);
        assert!(f.evaluate(3700));
        assert!(!f.sync.advert_hold_released_at(3700), "not taken yet");
        // Taken, but the clock does not show it yet (a backward step it slews to): the clock
        // still shows a time 1000 s from the GPS time.
        f.sync.note_mesh_step_taken_at(3700, EPOCH + 3700);
        assert!(!f.sync.advert_hold_released_at(3700));
        // Shown: the hold ends, and the time is still not vouched for.
        f.sync.note_mesh_step_taken_at(3700, f.now);
        assert!(f.sync.advert_hold_released_at(3700));
        assert_eq!(f.sync.gps_set_at(), Some(100), "still not vouched for");
    }

    #[test]
    fn a_mesh_step_that_agrees_with_the_gps_time_ends_the_advert_hold() {
        // The clock is 1000 s behind the mesh, and the GPS time agrees with the mesh: the step
        // brings the clock to it.
        let mut f = Fixture::new(EPOCH, false);
        f.sync.note_gps_unvouched_at(100, EPOCH + 100 + 1000);
        f.g(6, 1000);
        assert!(f.evaluate(3700));
        f.sync.note_mesh_step_taken_at(3700, f.now);
        assert!(f.sync.advert_hold_released_at(3700));
        // Within the tolerance only: here the GPS time is the clock's, which the mesh steps
        // 1000 s away from it.
        let mut f = Fixture::new(EPOCH, false);
        f.sync.note_gps_unvouched_at(100, EPOCH + 100);
        f.g(6, 1000);
        assert!(f.evaluate(3700));
        f.sync.note_mesh_step_taken_at(3700, f.now);
        assert!(!f.sync.advert_hold_released_at(3700));
        // 600 s off is still within it.
        let mut f = Fixture::new(EPOCH, false);
        f.sync.note_gps_unvouched_at(100, EPOCH + 100 + 400);
        f.g(6, 1000);
        assert!(f.evaluate(3700));
        f.sync.note_mesh_step_taken_at(3700, f.now);
        assert!(f.sync.advert_hold_released_at(3700));
        // A step that is not applied (forward-only, backward) releases nothing.
        let mut f = Fixture::new(EPOCH, true);
        f.sync.note_gps_unvouched_at(100, EPOCH + 100 - 1000);
        f.g(6, -1000);
        assert!(!f.evaluate(3700));
        assert!(!f.sync.advert_hold_released_at(3700));
    }
}

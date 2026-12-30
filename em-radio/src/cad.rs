//! Adaptive CAD controller: learns the LBT detPeak offset from probe verdicts
//! (`adapters/radio/CadController.{h,cpp}`, `docs/ADAPTIVE_CAD.md`).
//!
//! Pure algorithm over a four-call hardware interface ([`CadHw`]). The radio decides when to
//! probe, runs the probe and feeds the verdicts in; this type keeps per-level statistics and
//! moves the operating offset. Radio-side only: it backs the `interference_threshold` /
//! LBT path, not a `MeshHandler` hook.

use crate::timing::LBT_CAD_SYMBOLS_MIN;

/// Most sensitive probe level.
pub const CAD_LEVEL_MIN: i8 = -8;
/// Least sensitive probe level.
pub const CAD_LEVEL_MAX: i8 = 12;
/// Number of probe levels.
pub const CAD_NUM_LEVELS: usize = (CAD_LEVEL_MAX as i32 - CAD_LEVEL_MIN as i32 + 1) as usize;
/// Dry-run sweep window start (auto off).
pub const CAD_SWEEP_MIN: i8 = -4;
/// Dry-run sweep window end (auto off).
pub const CAD_SWEEP_MAX: i8 = 4;
/// At least 5 %/level false-positive change counts as steep.
pub const CAD_KNEE_SLOPE_PERMILLE: i32 = 50;
/// At most 5 % false positives is clean enough to descend.
pub const CAD_PLATEAU_CLEAN_PERMILLE: i32 = 50;
/// Per-level samples before a step call.
pub const CAD_STEP_MIN_PROBES: u16 = 120;
/// Hysteresis band below the airtime cap, percent.
pub const CAD_BUSY_DEFER_HYST_PCT: i32 = 40;
/// Samples before the safety rung may act.
pub const CAD_SAFETY_MIN_PROBES: u16 = 20;
/// At least 90 % busy is the detector, not the channel.
pub const CAD_SAFETY_PATHOLOGICAL_PERMILLE: i32 = 900;
/// Probes, over all levels, between two halvings of the counters: 6 h at a 15 s probe interval.
/// Counted in probes, not time: a neighbour level gets a quarter of them and has to pass
/// [`CAD_STEP_MIN_PROBES`] in between, at any interval.
pub const CAD_STATS_DECAY_PROBES: u16 = 1440;

/// The detPeak side of the chip, as the controller sees it.
pub trait CadHw {
    /// Family base detPeak at the current SF/BW; 0 = no adaptive CAD.
    fn cad_base_peak(&self) -> u8;
    /// The driver's absolute detPeak lower clamp; 0 = none reported.
    fn cad_peak_min(&self) -> u8;
    /// The driver's absolute detPeak upper clamp; 0 = none reported.
    fn cad_peak_max(&self) -> u8;
    /// Programs the offset used by every subsequent LBT CAD.
    fn cad_set_peak_offset(&mut self, offset: i8);
}

/// Counters for one probe level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LevelStats {
    /// Probes run at this level.
    pub probes: u16,
    /// Raw busy verdicts.
    pub busy: u16,
    /// Busy with nothing decoded after it (false positive).
    pub fp: u16,
    /// Busy that turned into a received packet (true positive).
    pub tp: u16,
}

/// Ground truth for a pending busy probe (`resolvePending` outcome).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingOutcome {
    /// A packet was received: true positive.
    Packet,
    /// The chip timed out with nothing: false positive.
    Timeout,
    /// No terminal event; the sample is withdrawn.
    Unresolved,
}

/// A busy probe awaiting its ground truth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pending {
    level: i8,
    deadline_ms: i64,
}

/// The adaptive CAD controller.
#[derive(Clone, Debug)]
pub struct CadController<H: CadHw> {
    hw: H,
    stats: [LevelStats; CAD_NUM_LEVELS],
    auto: bool,
    offset: i8,
    temp_offset: i8,
    visiting: bool,
    busycap_pct: u8,
    probe_rr: u8,
    probes_since_decay: u16,
    pending: Option<Pending>,
}

fn slot(level: i32) -> Option<usize> {
    usize::try_from(level - i32::from(CAD_LEVEL_MIN))
        .ok()
        .filter(|&i| i < CAD_NUM_LEVELS)
}

impl<H: CadHw> CadController<H> {
    /// A controller with auto off, offset 0, over `hw`. Nothing is programmed until
    /// [`configure`](Self::configure).
    pub const fn new(hw: H) -> Self {
        Self {
            hw,
            stats: [LevelStats {
                probes: 0,
                busy: 0,
                fp: 0,
                tp: 0,
            }; CAD_NUM_LEVELS],
            auto: false,
            offset: 0,
            temp_offset: 0,
            visiting: false,
            busycap_pct: 0,
            probe_rr: 0,
            probes_since_decay: 0,
            pending: None,
        }
    }

    /// The hardware interface.
    pub const fn hw(&self) -> &H {
        &self.hw
    }

    /// The hardware interface, mutably.
    pub const fn hw_mut(&mut self) -> &mut H {
        &mut self.hw
    }

    /// Applies the CAD prefs. `stored_base` is the base the persisted offset was learned against
    /// (0 = unknown); across a base-table change the peak is kept, not the offset. Programs the
    /// hardware.
    pub fn configure(&mut self, auto_enabled: bool, offset: i8, busycap_pct: u8, stored_base: u8) {
        let lo = self.level_min_eff();
        let hi = self.level_max_eff();
        let base = self.hw.cad_base_peak();
        let mut off = i32::from(offset);
        if stored_base != 0 && base != 0 && stored_base != base {
            off += i32::from(stored_base) - i32::from(base);
        }
        // Sequential like the C (min then max): `clamp` would panic when lo > hi.
        let off = off.max(i32::from(lo)).min(i32::from(hi));
        self.auto = auto_enabled;
        self.offset = off as i8;
        self.busycap_pct = busycap_pct;
        self.hw.cad_set_peak_offset(self.effective_offset());
    }

    /// Whether the optimiser is on.
    pub const fn auto_enabled(&self) -> bool {
        self.auto
    }

    /// The airtime cap, percent (0 = off).
    pub const fn busycap_pct(&self) -> u8 {
        self.busycap_pct
    }

    /// The configured offset: the value that is persisted.
    pub const fn offset(&self) -> i8 {
        self.offset
    }

    /// The offset the chip is programmed with (the visitor's during a visit).
    pub const fn effective_offset(&self) -> i8 {
        if self.visiting {
            self.temp_offset
        } else {
            self.offset
        }
    }

    /// A temporary radio override is up. `new_preset`: the radio moved to a preset it was not
    /// running, so the visit starts at offset 0; otherwise the running offset is kept.
    pub fn begin_visit(&mut self, new_preset: bool) {
        self.temp_offset = if new_preset { 0 } else { self.offset };
        self.visiting = true;
        self.hw.cad_set_peak_offset(self.effective_offset());
    }

    /// The override ended; restores the configured offset.
    pub fn end_visit(&mut self) {
        self.visiting = false;
        self.hw.cad_set_peak_offset(self.effective_offset());
    }

    /// Whether a visit is in progress.
    pub const fn visiting(&self) -> bool {
        self.visiting
    }

    /// Lowest usable level: `CAD_LEVEL_MIN`, raised so every level programs a distinct peak
    /// under the driver's clamp.
    pub fn level_min_eff(&self) -> i8 {
        let base = i32::from(self.hw.cad_base_peak());
        let pmin = i32::from(self.hw.cad_peak_min());
        if base == 0 || pmin == 0 || base + i32::from(CAD_LEVEL_MIN) >= pmin {
            CAD_LEVEL_MIN
        } else {
            // Wraps past 127 like the C `(int8_t)` cast.
            (pmin - base) as i8
        }
    }

    /// Highest usable level, lowered under the driver's upper clamp.
    pub fn level_max_eff(&self) -> i8 {
        let base = i32::from(self.hw.cad_base_peak());
        let pmax = i32::from(self.hw.cad_peak_max());
        if base == 0 || pmax == 0 || pmax - base >= i32::from(CAD_LEVEL_MAX) {
            CAD_LEVEL_MAX
        } else {
            // Wraps like the C `(int8_t)` cast.
            (pmax - base) as i8
        }
    }

    /// Clears the statistics and any pending probe.
    pub fn reset_stats(&mut self) {
        self.stats = [LevelStats::default(); CAD_NUM_LEVELS];
        self.probe_rr = 0;
        self.probes_since_decay = 0;
        self.pending = None;
    }

    /// Halves every counter.
    pub fn decay_stats(&mut self) {
        for s in &mut self.stats {
            s.probes >>= 1;
            s.busy >>= 1;
            s.fp >>= 1;
            s.tp >>= 1;
        }
    }

    /// Counters for `level`; zeroes for a level outside the static window.
    pub fn stats(&self, level: i8) -> LevelStats {
        slot(i32::from(level))
            .map(|i| self.stats[i])
            .unwrap_or_default()
    }

    /// The level to probe next.
    pub fn pick_probe_level(&mut self) -> i8 {
        self.probe_rr = self.probe_rr.wrapping_add(1);
        if !self.auto {
            // Parked outside the sweep window: probe where the operator is.
            if !(CAD_SWEEP_MIN..=CAD_SWEEP_MAX).contains(&self.offset) {
                return self.offset;
            }
            let span = (CAD_SWEEP_MAX - CAD_SWEEP_MIN + 1) as u8;
            return CAD_SWEEP_MIN + (self.probe_rr % span) as i8;
        }
        // Operating level half the time, each neighbour a quarter.
        let lvl = match self.probe_rr & 3 {
            1 => self.offset.saturating_sub(1),
            3 => self.offset.saturating_add(1),
            _ => self.offset,
        };
        if lvl < self.level_min_eff() || lvl > self.level_max_eff() {
            self.offset
        } else {
            lvl
        }
    }

    /// Books one probe verdict at `level`, halving every counter first when
    /// [`CAD_STATS_DECAY_PROBES`] were booked since the last halving. Levels outside the static
    /// window are ignored.
    pub fn record_probe(&mut self, level: i8, busy: bool) {
        let Some(i) = slot(i32::from(level)) else {
            return;
        };
        if self.probes_since_decay >= CAD_STATS_DECAY_PROBES {
            self.decay_stats();
            self.probes_since_decay = 0;
        }
        self.probes_since_decay += 1;
        let s = &mut self.stats[i];
        s.probes += 1;
        if busy {
            s.busy += 1;
        }
    }

    /// A busy probe whose ground truth arrives later (CAD_RX).
    pub fn set_pending(&mut self, level: i8, deadline_ms: i64) {
        self.pending = Some(Pending { level, deadline_ms });
    }

    /// Whether a probe awaits its verdict.
    pub const fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Level of the pending probe.
    pub fn pending_level(&self) -> Option<i8> {
        self.pending.map(|p| p.level)
    }

    /// Deadline of the pending probe, 0 when none.
    pub fn pending_deadline(&self) -> i64 {
        self.pending.map_or(0, |p| p.deadline_ms)
    }

    /// Books the pending probe's ground truth; an unresolved one is withdrawn (probe and busy,
    /// so both rates stay over the same population).
    pub fn resolve_pending(&mut self, outcome: PendingOutcome) {
        let Some(p) = self.pending.take() else { return };
        let Some(i) = slot(i32::from(p.level)) else {
            return;
        };
        let s = &mut self.stats[i];
        match outcome {
            PendingOutcome::Packet => s.tp = s.tp.saturating_add(1),
            PendingOutcome::Timeout => s.fp = s.fp.saturating_add(1),
            PendingOutcome::Unresolved => {
                s.probes = s.probes.saturating_sub(1);
                s.busy = s.busy.saturating_sub(1);
            }
        }
    }

    /// After a verdict: the safety rung first; the optimiser only when safety did not act and
    /// auto is on.
    pub fn adapt(&mut self) {
        if !self.safety_step() && self.auto {
            self.staircase_step();
        }
    }

    /// False-positive rate in permille at stats index `idx`, or `None` with too few samples.
    fn fp_rate(&self, idx: i32) -> Option<i32> {
        let s = self.stats.get(usize::try_from(idx).ok()?)?;
        (s.probes >= CAD_STEP_MIN_PROBES)
            .then(|| (u32::from(s.fp) * 1000 / u32::from(s.probes)) as i32)
    }

    /// Total busy (defer) rate in permille, or `None` with too few samples.
    fn busy_rate(&self, idx: i32) -> Option<i32> {
        let s = self.stats.get(usize::try_from(idx).ok()?)?;
        (s.probes >= CAD_STEP_MIN_PROBES)
            .then(|| (u32::from(s.busy) * 1000 / u32::from(s.probes)) as i32)
    }

    fn step_offset(&mut self, to: i8) {
        self.offset = to;
        self.hw.cad_set_peak_offset(to);
    }

    /// Knee-seeking optimiser: steps toward the most sensitive level whose false-positive rate
    /// has bottomed out, using slopes so it does not depend on a site's floor.
    pub fn staircase_step(&mut self) {
        let oi = i32::from(self.offset) - i32::from(CAD_LEVEL_MIN);
        let Some(r_op) = self.fp_rate(oi) else { return };
        let r_up = self.fp_rate(oi + 1);
        let r_dn = self.fp_rate(oi - 1);
        let cap = i32::from(self.busycap_pct) * 10;

        if self.offset < self.level_max_eff()
            && r_up.is_some_and(|r_up| r_op - r_up >= CAD_KNEE_SLOPE_PERMILLE)
        {
            self.step_offset(self.offset + 1);
            return;
        }

        // Down only on a flat, already-clean plateau, and not into the airtime cap.
        let busy_ok = cap == 0
            || self
                .busy_rate(oi - 1)
                .is_none_or(|b| b <= cap - (cap * CAD_BUSY_DEFER_HYST_PCT) / 100);
        if self.offset > self.level_min_eff()
            && r_dn.is_some_and(|r_dn| r_dn - r_op < CAD_KNEE_SLOPE_PERMILLE)
            && r_op <= CAD_PLATEAU_CLEAN_PERMILLE
            && busy_ok
        {
            self.step_offset(self.offset - 1);
        }
    }

    /// Airtime protection; runs regardless of auto. `true` when it moved the offset.
    pub fn safety_step(&mut self) -> bool {
        if self.offset >= self.level_max_eff() {
            return false;
        }
        let Some(oi) = slot(i32::from(self.offset)) else {
            return false;
        };
        let s = self.stats[oi];
        if s.probes == 0 {
            return false;
        }
        let b_op = (u32::from(s.busy) * 1000 / u32::from(s.probes)) as i32;
        let cap = i32::from(self.busycap_pct) * 10;
        let pathological =
            s.probes >= CAD_SAFETY_MIN_PROBES && b_op >= CAD_SAFETY_PATHOLOGICAL_PERMILLE;
        let over_cap = cap != 0 && s.probes >= CAD_STEP_MIN_PROBES && b_op > cap;
        if !pathological && !over_cap {
            return false;
        }
        self.step_offset(self.offset + 1);
        true
    }

    /// The node's own TX is being refused: one step less sensitive, whatever auto and the stats
    /// say. During a visit it steps the visitor's offset. `false` at the top of the window.
    pub fn relax_on_tx_starvation(&mut self) -> bool {
        let max = self.level_max_eff();
        let off = if self.visiting {
            &mut self.temp_offset
        } else {
            &mut self.offset
        };
        if *off >= max {
            return false;
        }
        *off += 1;
        self.hw.cad_set_peak_offset(self.effective_offset());
        true
    }
}

/// A [`CadHw`] that only remembers what the service wrote from the chip's caps. No SPI: the
/// service reads `programmed` when it runs a CAD.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CadHwShadow {
    /// Family base detPeak (`ChipCaps::cad_base_peak`); 0 = radio not configured.
    pub base: u8,
    /// Driver clamp, lower bound; 0 = none.
    pub pmin: u8,
    /// Driver clamp, upper bound; 0 = none.
    pub pmax: u8,
    /// The offset last programmed by the controller.
    pub programmed: i8,
}

impl CadHw for CadHwShadow {
    fn cad_base_peak(&self) -> u8 {
        self.base
    }
    fn cad_peak_min(&self) -> u8 {
        self.pmin
    }
    fn cad_peak_max(&self) -> u8 {
        self.pmax
    }
    fn cad_set_peak_offset(&mut self, offset: i8) {
        self.programmed = offset;
    }
}

/// RSSI burst counters shown by the status line (`_rssi_*` in ZephCore).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RssiBurstStats {
    /// Bursts folded into the floor.
    pub bursts: u32,
    /// Sum of per-burst spreads, dB.
    pub spread_sum: u32,
    /// Bursts with zero spread.
    pub degenerate: u32,
    /// Reads that returned a sample.
    pub reads_ok: u32,
    /// Reads refused because the chip was busy.
    pub reads_busy: u32,
    /// Bursts given up.
    pub abandoned: u32,
    /// Reads blocked by duty-cycle sleep.
    pub dc_blocked: u32,
}

/// The CAD prefs as the CLI stores them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CadConfig {
    /// Optimiser on.
    pub auto: bool,
    /// Persisted offset.
    pub offset: i8,
    /// Probe interval in seconds; 0 = probing off.
    pub probe_interval_s: u8,
    /// Airtime cap, percent (0 = off).
    pub busycap_pct: u8,
    /// The base the offset was learned against (0 = unknown).
    pub stored_base: u8,
}

/// Everything the adaptive CAD needs to share between the service and [`RadioControl`]
/// (`crate::RadioControl`). Kept behind one short lock; copy it out to format it.
#[derive(Clone, Debug)]
pub struct CadState {
    /// The controller over the shadow of the chip's caps.
    pub ctl: CadController<CadHwShadow>,
    /// 0 = probing off.
    pub probe_interval_s: u8,
    /// Last inputs, re-applied when the base changes.
    pub prefs: CadConfig,
    /// RSSI burst counters.
    pub bursts: RssiBurstStats,
    /// The chip can run a CAD_RX calibration probe (ZephCore `hwCadRxTimeoutMs() != 0`).
    /// The service sets it from the chip; false prints ` probe:n/a`.
    pub probe_supported: bool,
    /// Symbols of the pre-TX CAD at the current SF, which `ctl`'s base peak and statistics belong
    /// to. Set by the service with the base.
    pub symbols: u8,
}

impl CadState {
    /// An unconfigured state: base 0, auto off, probing off.
    pub const fn new() -> Self {
        Self {
            ctl: CadController::new(CadHwShadow {
                base: 0,
                pmin: 0,
                pmax: 0,
                programmed: 0,
            }),
            probe_interval_s: 0,
            prefs: CadConfig {
                auto: false,
                offset: 0,
                probe_interval_s: 0,
                busycap_pct: 0,
                stored_base: 0,
            },
            bursts: RssiBurstStats {
                bursts: 0,
                spread_sum: 0,
                degenerate: 0,
                reads_ok: 0,
                reads_busy: 0,
                abandoned: 0,
                dc_blocked: 0,
            },
            probe_supported: false,
            symbols: LBT_CAD_SYMBOLS_MIN,
        }
    }
}

impl Default for CadState {
    fn default() -> Self {
        Self::new()
    }
}

/// `snprintf` into a buffer of `cap` bytes: at most `cap - 1` bytes are kept, the rest is cut.
struct Trunc<'a> {
    out: &'a mut dyn core::fmt::Write,
    left: usize,
}

impl core::fmt::Write for Trunc<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let mut take = s.len().min(self.left);
        while !s.is_char_boundary(take) {
            take -= 1;
        }
        self.left -= take;
        self.out.write_str(&s[..take])
    }
}

/// ZephCore `LoRaRadio::formatCadStatus`, byte for byte, into `out` truncated like a `cap` byte
/// `snprintf` buffer (`cap - 1` bytes). Returns false when `out` fails.
pub fn format_cad_status(s: &CadState, out: &mut dyn core::fmt::Write, cap: usize) -> bool {
    let mut w = Trunc {
        out,
        left: cap.saturating_sub(1),
    };
    write_cad_status(s, &mut w, cap).is_ok()
}

fn write_cad_status(s: &CadState, w: &mut Trunc<'_>, cap: usize) -> core::fmt::Result {
    use core::fmt::Write as _;
    let c = &s.ctl;
    let base = c.hw().base;
    if base == 0 {
        return w.write_str("cad n/a");
    }
    let b = &s.bursts;
    let spread_mean10 = b
        .spread_sum
        .wrapping_mul(10)
        .wrapping_add(b.bursts / 2)
        .checked_div(b.bursts)
        .unwrap_or(0);
    let degen_pct = b
        .degenerate
        .wrapping_mul(100)
        .wrapping_add(b.bursts / 2)
        .checked_div(b.bursts)
        .unwrap_or(0);
    let eff_off = i32::from(c.effective_offset());
    let mode = if c.visiting() {
        "tmp"
    } else if c.auto_enabled() {
        "on"
    } else {
        "off"
    };
    write!(
        w,
        "a:{mode} o:{eff_off} pk:{}(b{base}/{}s) sp:{}.{}/{degen_pct}%",
        i32::from(base) + eff_off,
        s.symbols,
        spread_mean10 / 10,
        spread_mean10 % 10,
    )?;
    if cap >= 200 {
        write!(
            w,
            "({} r{}/b{}/a{}/d{})",
            b.bursts, b.reads_ok, b.reads_busy, b.abandoned, b.dc_blocked
        )?;
    }
    write!(w, " bc:{}%", c.busycap_pct())?;
    if !s.probe_supported {
        w.write_str(" probe:n/a")?;
    }
    let lmin = i32::from(c.level_min_eff());
    let lmax = i32::from(c.level_max_eff());
    let cur = eff_off.max(lmin).min(lmax);
    let (mut lo, mut hi) = (cur - 1, cur + 1);
    if lo < lmin {
        lo = lmin;
        hi = lo + 2;
    }
    if hi > lmax {
        hi = lmax;
        lo = hi - 2;
    }
    lo = lo.max(i32::from(CAD_LEVEL_MIN));
    hi = hi.min(i32::from(CAD_LEVEL_MAX));
    for lvl in lo..=hi {
        // Levels outside i8 cannot occur: lo/hi are clamped to the static window above.
        let st = c.stats(i8::try_from(lvl).unwrap_or(0));
        let fp_pct = if st.probes == 0 {
            0
        } else {
            (u32::from(st.fp) * 100 + u32::from(st.probes) / 2) / u32::from(st.probes)
        };
        write!(
            w,
            "\n{}{lvl:+}({}) {}p {}b {}f {}t {fp_pct}%",
            if lvl == cur { '*' } else { ' ' },
            i32::from(base) + lvl,
            st.probes,
            st.busy,
            st.fp,
            st.tp,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::String;

    use super::*;

    struct FakeHw {
        base: u8,
        pmin: u8,
        pmax: u8,
        programmed: i32,
        writes: u32,
    }
    impl FakeHw {
        fn new() -> Self {
            Self {
                base: 20,
                pmin: 0,
                pmax: 0,
                programmed: 99,
                writes: 0,
            }
        }
    }
    impl CadHw for FakeHw {
        fn cad_base_peak(&self) -> u8 {
            self.base
        }
        fn cad_peak_min(&self) -> u8 {
            self.pmin
        }
        fn cad_peak_max(&self) -> u8 {
            self.pmax
        }
        fn cad_set_peak_offset(&mut self, offset: i8) {
            self.programmed = i32::from(offset);
            self.writes += 1;
        }
    }

    fn ctl() -> CadController<FakeHw> {
        CadController::new(FakeHw::new())
    }
    fn configured(auto: bool, off: i8, cap: u8) -> CadController<FakeHw> {
        let mut c = ctl();
        c.configure(auto, off, cap, 0);
        c
    }
    fn feed(c: &mut CadController<FakeHw>, level: i8, probes: u16, busy: u16, fp: u16) {
        for i in 0..probes {
            c.record_probe(level, i < busy);
        }
        for _ in 0..fp {
            c.set_pending(level, 0);
            c.resolve_pending(PendingOutcome::Timeout);
        }
    }

    /// UNIT-CAD-001.
    #[test]
    fn unit_cad_001_level_window() {
        let mut c = ctl();
        assert!(c.level_min_eff() == CAD_LEVEL_MIN && c.level_max_eff() == CAD_LEVEL_MAX);
        c.hw_mut().pmin = 12;
        c.hw_mut().pmax = 48;
        assert_eq!(c.level_min_eff(), CAD_LEVEL_MIN);
        c.hw_mut().base = 18;
        assert_eq!(c.level_min_eff(), -6);
        c.hw_mut().base = 40;
        assert_eq!(c.level_max_eff(), 8);
        c.hw_mut().base = 0;
        assert!(c.level_min_eff() == CAD_LEVEL_MIN && c.level_max_eff() == CAD_LEVEL_MAX);
    }

    /// UNIT-CAD-002.
    #[test]
    fn unit_cad_002_reanchor_and_clamp() {
        let mut c = ctl();
        c.hw_mut().base = 44;
        c.configure(true, -7, 15, 51);
        assert!(
            c.offset() == 0 && c.hw().programmed == 0 && c.auto_enabled() && c.busycap_pct() == 15
        );
        c.configure(true, -7, 15, 0);
        assert_eq!(c.offset(), -7);
        c.configure(true, -7, 15, 44);
        assert_eq!(c.offset(), -7);
        c.hw_mut().pmin = 40;
        c.configure(false, -7, 0, 0);
        assert!(c.offset() == -4 && c.hw().programmed == -4);
        c.hw_mut().pmin = 0;
        c.configure(false, 12, 0, 20);
        assert_eq!(c.offset(), CAD_LEVEL_MIN);
    }

    /// UNIT-CAD-003.
    #[test]
    fn unit_cad_003_staircase() {
        {
            let mut c = configured(true, 0, 0);
            feed(&mut c, 0, 200, 60, 60);
            feed(&mut c, 1, 200, 20, 20);
            c.staircase_step();
            assert!(c.offset() == 1 && c.hw().programmed == 1);
        }
        {
            let mut c = configured(true, 0, 0);
            feed(&mut c, 0, 200, 4, 4);
            feed(&mut c, -1, 200, 8, 8);
            c.staircase_step();
            assert!(c.offset() == -1 && c.hw().programmed == -1);
        }
        {
            let mut c = configured(true, 0, 0);
            feed(&mut c, 0, 200, 4, 4);
            feed(&mut c, -1, 200, 40, 40);
            feed(&mut c, 1, 200, 2, 2);
            c.staircase_step();
            assert_eq!(c.offset(), 0);
        }
        {
            let mut c = configured(true, 0, 0);
            feed(&mut c, 0, 200, 20, 20);
            feed(&mut c, -1, 200, 22, 22);
            c.staircase_step();
            assert_eq!(c.offset(), 0);
        }
        {
            let mut c = configured(true, 0, 0);
            feed(&mut c, 0, CAD_STEP_MIN_PROBES - 1, 60, 60);
            feed(&mut c, 1, 200, 0, 0);
            c.staircase_step();
            assert_eq!(c.offset(), 0);
        }
    }

    /// UNIT-CAD-004.
    #[test]
    fn unit_cad_004_busycap_hysteresis() {
        let mut c = configured(true, 0, 25);
        feed(&mut c, 0, 200, 4, 4);
        feed(&mut c, -1, 200, 40, 8);
        c.staircase_step();
        assert_eq!(c.offset(), 0);
        let mut c = configured(true, 0, 25);
        feed(&mut c, 0, 200, 4, 4);
        feed(&mut c, -1, 200, 30, 8);
        c.staircase_step();
        assert_eq!(c.offset(), -1);
        let mut c = configured(true, 0, 10);
        feed(&mut c, 0, 200, 4, 4);
        feed(&mut c, -1, 200, 12, 8);
        c.staircase_step();
        assert_eq!(c.offset(), -1);
    }

    /// UNIT-CAD-005.
    #[test]
    fn unit_cad_005_safety_rung() {
        let mut c = configured(false, 0, 0);
        feed(
            &mut c,
            0,
            CAD_SAFETY_MIN_PROBES - 1,
            CAD_SAFETY_MIN_PROBES - 1,
            0,
        );
        assert!(!c.safety_step());
        c.record_probe(0, true);
        assert!(c.safety_step() && c.offset() == 1 && c.hw().programmed == 1);

        let mut c = configured(false, 0, 10);
        feed(&mut c, 0, CAD_STEP_MIN_PROBES - 1, 13, 0);
        assert!(!c.safety_step());
        c.record_probe(0, true);
        assert!(c.safety_step() && c.offset() == 1);

        let mut c = configured(false, 0, 0);
        feed(&mut c, 0, 200, 100, 0);
        assert!(!c.safety_step());

        let mut c = configured(false, CAD_LEVEL_MAX, 0);
        feed(&mut c, CAD_LEVEL_MAX, 50, 50, 0);
        assert!(!c.safety_step());

        let mut c = configured(false, 0, 0);
        feed(&mut c, 0, 20, 20, 0);
        feed(&mut c, 1, 200, 0, 0);
        c.adapt();
        assert_eq!(c.offset(), 1);
    }

    /// UNIT-CAD-006.
    #[test]
    fn unit_cad_006_visit_and_starvation() {
        let mut c = ctl();
        c.configure(true, 2, 0, 0);
        c.begin_visit(true);
        assert!(c.visiting() && c.effective_offset() == 0 && c.hw().programmed == 0);
        assert!(c.relax_on_tx_starvation());
        assert!(c.effective_offset() == 1 && c.hw().programmed == 1 && c.offset() == 2);
        c.configure(true, 3, 0, 0);
        assert!(c.offset() == 3 && c.hw().programmed == 1);
        c.end_visit();
        assert!(!c.visiting() && c.hw().programmed == 3);
        c.begin_visit(false);
        assert_eq!(c.effective_offset(), 3);
        c.end_visit();
        assert!(c.relax_on_tx_starvation() && c.offset() == 4 && c.hw().programmed == 4);
        c.configure(false, CAD_LEVEL_MAX, 0, 0);
        assert!(!c.relax_on_tx_starvation() && c.offset() == CAD_LEVEL_MAX);
    }

    /// UNIT-CAD-007.
    #[test]
    fn unit_cad_007_probe_levels() {
        {
            let mut c = configured(false, 0, 0);
            let mut seen = [0; (CAD_SWEEP_MAX - CAD_SWEEP_MIN + 1) as usize];
            for _ in 0..seen.len() {
                let l = c.pick_probe_level();
                assert!((CAD_SWEEP_MIN..=CAD_SWEEP_MAX).contains(&l));
                seen[(l - CAD_SWEEP_MIN) as usize] += 1;
            }
            assert!(seen.iter().all(|&n| n == 1));
        }
        {
            let mut c = configured(false, -8, 0);
            for _ in 0..5 {
                assert_eq!(c.pick_probe_level(), -8);
            }
        }
        {
            let mut c = configured(true, 0, 0);
            for l in [-1, 0, 1, 0, -1, 0, 1, 0] {
                assert_eq!(c.pick_probe_level(), l);
            }
        }
        {
            let mut c = ctl();
            c.hw_mut().pmin = 20;
            c.configure(true, 0, 0, 0);
            for l in [0, 0, 1, 0] {
                assert_eq!(c.pick_probe_level(), l);
            }
        }
    }

    /// UNIT-CAD-008.
    #[test]
    fn unit_cad_008_pending() {
        let mut c = ctl();
        assert!(!c.has_pending());
        c.record_probe(0, true);
        c.set_pending(0, 500);
        assert!(c.has_pending() && c.pending_level() == Some(0) && c.pending_deadline() == 500);
        c.resolve_pending(PendingOutcome::Packet);
        assert!(!c.has_pending() && c.stats(0).tp == 1 && c.stats(0).fp == 0);
        c.record_probe(0, true);
        c.set_pending(0, 900);
        c.resolve_pending(PendingOutcome::Timeout);
        assert!(c.stats(0).fp == 1 && c.stats(0).probes == 2 && c.stats(0).busy == 2);
        c.record_probe(0, true);
        c.set_pending(0, 900);
        c.resolve_pending(PendingOutcome::Unresolved);
        assert!(c.stats(0).probes == 2 && c.stats(0).busy == 2);
        c.record_probe(0, true);
        c.set_pending(0, 900);
        c.reset_stats();
        assert!(!c.has_pending() && c.pending_deadline() == 0 && c.stats(0).probes == 0);
        for _ in 0..CAD_STATS_DECAY_PROBES {
            c.record_probe(3, false);
        }
        assert_eq!(c.stats(3).probes, CAD_STATS_DECAY_PROBES);
        c.record_probe(3, true);
        assert!(c.stats(3).probes == 721 && c.stats(3).busy == 1);
        c.decay_stats();
        assert!(c.stats(3).probes == 360 && c.stats(3).busy == 0);
    }

    /// The halving counts the probes of all levels, and starts over with the statistics.
    #[test]
    fn decay_counts_probes_over_all_levels() {
        let mut c = ctl();
        for i in 0..CAD_STATS_DECAY_PROBES {
            c.record_probe(if i % 2 == 0 { 0 } else { 1 }, true);
        }
        assert_eq!((c.stats(0).probes, c.stats(1).probes), (720, 720));
        c.record_probe(-1, false);
        assert_eq!((c.stats(0).probes, c.stats(1).probes), (360, 360));
        assert_eq!(c.stats(-1).probes, 1);
        for _ in 0..CAD_STATS_DECAY_PROBES - 1 {
            c.record_probe(2, false);
        }
        c.reset_stats();
        for _ in 0..CAD_STATS_DECAY_PROBES {
            c.record_probe(2, false);
        }
        assert_eq!(c.stats(2).probes, CAD_STATS_DECAY_PROBES);
    }

    /// Probes come at any interval: a neighbour gets a quarter of them and still reaches the
    /// samples a step needs, so the optimiser steps.
    #[test]
    fn a_neighbour_level_warms_up_however_slowly_probes_come() {
        let mut c = configured(true, 0, 0);
        for _ in 0..4 * CAD_STATS_DECAY_PROBES {
            let level = c.pick_probe_level();
            c.record_probe(level, false);
        }
        for level in [-1, 1] {
            assert!(c.stats(level).probes >= CAD_STEP_MIN_PROBES, "{level}");
        }
        c.staircase_step();
        assert_eq!(c.offset(), -1);
    }

    #[test]
    fn configure_with_inverted_window_does_not_panic() {
        let mut c = ctl();
        c.hw_mut().pmin = 40; // lo = 20
        c.hw_mut().base = 20;
        c.hw_mut().pmax = 32; // hi = 12 < lo
        c.configure(true, 5, 0, 0);
        assert_eq!(c.offset(), 12); // max applied last, as in C
    }

    #[test]
    fn out_of_window_levels_and_extremes_do_not_panic() {
        let mut c = configured(true, 0, 0);
        c.record_probe(100, true);
        c.record_probe(-100, true);
        assert_eq!(c.stats(100), LevelStats::default());
        c.set_pending(100, 1);
        c.resolve_pending(PendingOutcome::Packet);
        c.resolve_pending(PendingOutcome::Packet);
        let mut c = configured(true, CAD_LEVEL_MAX, 0);
        feed(&mut c, CAD_LEVEL_MAX, 200, 0, 0);
        c.adapt();
        let mut c = configured(true, CAD_LEVEL_MIN, 0);
        for _ in 0..8 {
            let l = c.pick_probe_level();
            assert!(l >= CAD_LEVEL_MIN);
        }
        c.adapt();
    }

    fn state(auto: bool, off: i8, cap: u8) -> CadState {
        let mut s = CadState::new();
        s.ctl.hw_mut().base = 20;
        s.ctl.configure(auto, off, cap, 0);
        s
    }

    fn fmt(s: &CadState, cap: usize) -> String {
        let mut out = String::new();
        assert!(format_cad_status(s, &mut out, cap));
        out
    }

    /// Golden: `snprintf(buf, cap, "cad n/a")` when the base is 0.
    #[test]
    fn status_na_when_base_zero() {
        assert_eq!(fmt(&CadState::new(), 160), "cad n/a");
        assert_eq!(fmt(&CadState::new(), 5), "cad ");
    }

    /// Golden: `"a:%s o:%d pk:%d(b%u/4s) sp:%u.%u/%u%%"`, ` bc:%u%%`, ` probe:n/a`, then
    /// `"\n%c%+d(%d) %up %ub %uf %ut %u%%"` for three rungs.
    #[test]
    fn status_fresh_remote_cap() {
        let mut s = state(true, 0, 5);
        s.bursts.reads_ok = 99; // hidden below cap 200
        assert_eq!(
            fmt(&s, 160),
            "a:on o:0 pk:20(b20/4s) sp:0.0/0% bc:5% probe:n/a\n -1(19) 0p 0b 0f 0t 0%\n*+0(20) 0p 0b 0f 0t 0%\n +1(21) 0p 0b 0f 0t 0%"
        );
    }

    /// Golden: burst counters at cap >= 200, probing supported, a populated level.
    #[test]
    fn status_local_cap_with_counts() {
        let mut s = state(true, 0, 5);
        s.probe_supported = true;
        s.bursts = RssiBurstStats {
            bursts: 3,
            spread_sum: 7,
            degenerate: 1,
            reads_ok: 10,
            reads_busy: 2,
            abandoned: 1,
            dc_blocked: 4,
        };
        for busy in [true, true, true, false] {
            s.ctl.record_probe(0, busy);
        }
        s.ctl.set_pending(0, 1);
        s.ctl.resolve_pending(PendingOutcome::Timeout);
        s.ctl.set_pending(0, 1);
        s.ctl.resolve_pending(PendingOutcome::Packet);
        assert_eq!(
            fmt(&s, 200),
            "a:on o:0 pk:20(b20/4s) sp:2.3/33%(3 r10/b2/a1/d4) bc:5%\n -1(19) 0p 0b 0f 0t 0%\n*+0(20) 4p 3b 1f 1t 25%\n +1(21) 0p 0b 0f 0t 0%"
        );
        // 199 is still a remote reply: no counters.
        assert!(!fmt(&s, 199).contains("(3 r"));
    }

    /// Golden: the window shifts at the bottom edge and a visit prints `tmp` and its offset.
    #[test]
    fn status_edges_and_visit() {
        let s = state(false, CAD_LEVEL_MIN, 0);
        assert_eq!(
            fmt(&s, 160),
            "a:off o:-8 pk:12(b20/4s) sp:0.0/0% bc:0% probe:n/a\n*-8(12) 0p 0b 0f 0t 0%\n -7(13) 0p 0b 0f 0t 0%\n -6(14) 0p 0b 0f 0t 0%"
        );
        let mut s = state(true, 3, 0);
        s.ctl.begin_visit(true);
        assert!(fmt(&s, 160).starts_with("a:tmp o:0 pk:20(b20/4s)"));
    }

    /// The top edge and a driver clamp narrowing the window.
    #[test]
    fn status_top_edge_and_clamp() {
        let s = state(true, CAD_LEVEL_MAX, 0);
        let t = fmt(&s, 160);
        assert!(t.ends_with(
            "\n +10(30) 0p 0b 0f 0t 0%\n +11(31) 0p 0b 0f 0t 0%\n*+12(32) 0p 0b 0f 0t 0%"
        ));
        let mut s = CadState::new();
        s.ctl.hw_mut().base = 20;
        s.ctl.hw_mut().pmax = 22;
        s.ctl.configure(true, 5, 0, 0);
        let t = fmt(&s, 160);
        assert!(t.starts_with("a:on o:2 pk:22"));
        assert!(
            t.ends_with("\n +0(20) 0p 0b 0f 0t 0%\n +1(21) 0p 0b 0f 0t 0%\n*+2(22) 0p 0b 0f 0t 0%")
        );
    }

    /// A sink that fails is reported.
    #[test]
    fn status_sink_error() {
        struct Bad;
        impl core::fmt::Write for Bad {
            fn write_str(&mut self, _: &str) -> core::fmt::Result {
                Err(core::fmt::Error)
            }
        }
        assert!(!format_cad_status(&state(true, 0, 0), &mut Bad, 160));
    }
}

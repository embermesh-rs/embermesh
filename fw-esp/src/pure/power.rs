//! The light-sleep policy of the ESP32-S3 servers (repeater, room server, sensor): when the chip
//! may sleep between events, the time it sleeps and the `get pm` reply. No hardware: the firmware
//! side (`crate::power`) feeds it the facts and holds or drops one esp-hal wake lock from the
//! answer.
//!
//! The chip sleeps (the automatic light sleep of esp-rtos) only while no wake lock is held. This
//! policy holds one for as long as any of these reasons stands:
//!
//! - `powersaving` is off (or not yet read from the stored settings);
//! - the awake window is open: [`AWAKE_WINDOW_MS`] after boot and after each user action (a
//!   button press, a byte typed on the USB console), so a person at the node can always reach it
//!   (the USB-Serial-JTAG stops while the chip sleeps, and the host sees the device go away);
//! - a USB host is on the bus ([`UsbProbe`]);
//! - the radio is not at rest: not ready yet, sending, or a frame in progress;
//! - maintenance runs (the OTA mode, a halt or reboot under way).
//!
//! A radio interrupt (DIO1) and the user button are level wake sources; the timers of the mesh
//! bound each sleep, so a node never sleeps past its next scheduled work.

use core::fmt;

/// Whether `powersaving` is on for a new node of a light-sleep repeater or room server (ZephCore
/// defaults it on there; a sensor's is off, which this follows). A node that already stored the
/// setting keeps it (see `NodePrefs::powersaving_upgrade`).
pub const DEFAULT_ON: bool = true;

/// How long the node stays awake after boot and after each user action, milliseconds (ZephCore's
/// console window of 10 minutes).
pub const AWAKE_WINDOW_MS: u64 = 10 * 60 * 1000;

/// One reason to stay awake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// `powersaving` is off, or not read yet.
    Disabled,
    /// The awake window after boot or a user action is open.
    Window,
    /// A USB host is on the bus.
    UsbHost,
    /// The radio is not ready, is sending or has a frame in progress.
    Radio,
    /// The OTA mode or a halt is under way.
    Maintenance,
}

impl Reason {
    /// Every reason, in the order of [`Reasons::iter`].
    pub const ALL: [Reason; 5] = [
        Reason::Disabled,
        Reason::Window,
        Reason::UsbHost,
        Reason::Radio,
        Reason::Maintenance,
    ];

    /// The reason's bit in a [`Reasons`].
    const fn bit(self) -> u8 {
        1 << self as u8
    }

    /// A short name for logs and tests.
    pub const fn name(self) -> &'static str {
        match self {
            Reason::Disabled => "disabled",
            Reason::Window => "window",
            Reason::UsbHost => "usb",
            Reason::Radio => "radio",
            Reason::Maintenance => "maintenance",
        }
    }
}

/// A set of [`Reason`]s. Empty means the chip may sleep.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reasons(u8);

impl Reasons {
    /// No reason: the chip may sleep.
    pub const NONE: Reasons = Reasons(0);

    /// Whether `r` is in the set.
    pub const fn contains(self, r: Reason) -> bool {
        self.0 & r.bit() != 0
    }

    /// Whether the set is empty.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The reasons in the set.
    pub fn iter(self) -> impl Iterator<Item = Reason> {
        Reason::ALL.into_iter().filter(move |r| self.contains(*r))
    }

    /// The set with `r` added.
    const fn with(self, r: Reason) -> Reasons {
        Reasons(self.0 | r.bit())
    }
}

/// The policy state: what the platform last said, and when the awake window ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// `powersaving` is on.
    enabled: bool,
    /// The awake window ends at this monotonic time, if one was ever opened.
    window_until_ms: Option<u64>,
    /// A USB host is on the bus.
    usb_host: bool,
    /// The radio is not at rest.
    radio_busy: bool,
    /// Maintenance is under way.
    maintenance: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self::new()
    }
}

impl Policy {
    /// The state before the first word of the platform: sleep disabled, the radio busy (not
    /// ready), no window. The platform opens the window at boot ([`Self::open_window`]).
    pub const fn new() -> Self {
        Self {
            enabled: false,
            window_until_ms: None,
            usb_host: false,
            radio_busy: true,
            maintenance: false,
        }
    }

    /// Sets `powersaving`.
    pub fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
    }

    /// Whether `powersaving` is on.
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    /// Opens the awake window at `now_ms` (boot, a button press, console input): it ends
    /// [`AWAKE_WINDOW_MS`] later. A later call moves the end on; it never shortens an open window.
    pub fn open_window(&mut self, now_ms: u64) {
        let until = now_ms.saturating_add(AWAKE_WINDOW_MS);
        self.window_until_ms = Some(self.window_until_ms.map_or(until, |u| u.max(until)));
    }

    /// Whether a USB host is on the bus.
    pub fn set_usb_host(&mut self, present: bool) {
        self.usb_host = present;
    }

    /// Whether the radio is not at rest (see [`Reason::Radio`]).
    pub fn set_radio_busy(&mut self, busy: bool) {
        self.radio_busy = busy;
    }

    /// Whether maintenance is under way (see [`Reason::Maintenance`]).
    pub fn set_maintenance(&mut self, on: bool) {
        self.maintenance = on;
    }

    /// Milliseconds the awake window has left at `now_ms` (0 when none is open).
    pub fn window_remaining_ms(&self, now_ms: u64) -> u64 {
        self.window_until_ms.map_or(0, |u| u.saturating_sub(now_ms))
    }

    /// Whole seconds the awake window has left (`powersaving on`'s "After N s").
    pub fn window_remaining_s(&self, now_ms: u64) -> u32 {
        u32::try_from(self.window_remaining_ms(now_ms) / 1000).unwrap_or(u32::MAX)
    }

    /// The reasons to stay awake at `now_ms`.
    pub fn reasons(&self, now_ms: u64) -> Reasons {
        let mut r = Reasons::NONE;
        if !self.enabled {
            r = r.with(Reason::Disabled);
        }
        if self.window_remaining_ms(now_ms) > 0 {
            r = r.with(Reason::Window);
        }
        if self.usb_host {
            r = r.with(Reason::UsbHost);
        }
        if self.radio_busy {
            r = r.with(Reason::Radio);
        }
        if self.maintenance {
            r = r.with(Reason::Maintenance);
        }
        r
    }

    /// Whether the chip may sleep at `now_ms`.
    pub fn may_sleep(&self, now_ms: u64) -> bool {
        self.reasons(now_ms).is_empty()
    }
}

/// What a [`UsbProbe`] sample says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// The frame number moved: a host has the bus up (also the first sample, until proven
    /// otherwise).
    Host,
    /// The frame number stands where it stood. After a sleep that proves nothing (the counter
    /// froze with the chip), so stay awake for [`RECHECK_MS`] and sample again.
    Recheck,
    /// Still frozen after the wait: no cable, or the host suspended the bus.
    Absent,
}

/// How long to wait before the second sample of a [`Probe::Recheck`], milliseconds: three start of
/// frame periods, so a host that is there has moved the counter.
pub const RECHECK_MS: u64 = 3;

/// Whether a USB host is on the bus, from the USB-Serial-JTAG's start-of-frame counter. A host
/// that has the bus up sends a start of frame every millisecond, so the 11-bit frame number moves
/// between two samples any whole number of milliseconds apart (except 2048 ms and its multiples,
/// so sample at another period, such as the 5 s of the board task). It stands still with no
/// cable, and while the host has suspended the bus. The counter also stands still while the chip
/// sleeps, so the first sample after a sleep that equals the last proves nothing: it asks for a
/// second one a few milliseconds later ([`Probe::Recheck`]) before it says [`Probe::Absent`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsbProbe {
    /// The frame number of the previous sample.
    last: Option<u16>,
    /// The last sample asked for a second one, which has not come yet.
    pending: bool,
}

impl UsbProbe {
    /// A probe that has not sampled yet.
    pub const fn new() -> Self {
        Self {
            last: None,
            pending: false,
        }
    }

    /// Takes a sample.
    pub fn sample(&mut self, frame: u16) -> Probe {
        let frame = frame & 0x7ff;
        let moved = self.last.is_none_or(|l| l != frame);
        self.last = Some(frame);
        if moved {
            self.pending = false;
            Probe::Host
        } else if self.pending {
            // Frozen across the wait, too. The next tick starts the check over: a sleep may
            // have frozen the counter again by then.
            self.pending = false;
            Probe::Absent
        } else {
            self.pending = true;
            Probe::Recheck
        }
    }
}

/// How long the chip was awake, from a clock that stops while it sleeps (the CPU cycle counter)
/// against one that does not (the system time).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SleepMeter {
    /// The previous sample: the system time (microseconds) and the cycle counter.
    last: Option<(u64, u32)>,
    /// Time since the first sample, microseconds.
    total_us: u64,
    /// The part of it the CPU ran, microseconds.
    awake_us: u64,
}

impl SleepMeter {
    /// A meter with no sample.
    pub const fn new() -> Self {
        Self {
            last: None,
            total_us: 0,
            awake_us: 0,
        }
    }

    /// Takes a sample: `now_us` the system time (it counts the time asleep), `cycles` the CPU
    /// cycle counter (it does not, and wraps at 2^32), `cycles_per_us` the CPU clock in MHz.
    /// Sample at least every `2^32 / cycles_per_us` microseconds (17 s at 240 MHz) while awake, or
    /// a wrap goes unseen and the awake time reads low.
    pub fn sample(&mut self, now_us: u64, cycles: u32, cycles_per_us: u32) {
        if let Some((t0, c0)) = self.last {
            let dt = now_us.saturating_sub(t0);
            let busy = u64::from(cycles.wrapping_sub(c0)) / u64::from(cycles_per_us.max(1));
            self.total_us += dt;
            // The CPU cannot have run longer than the time that passed (a clock step or the
            // cycles of the entry and exit of a sleep could say so).
            self.awake_us += busy.min(dt);
        }
        self.last = Some((now_us, cycles));
    }

    /// The time covered, microseconds.
    pub const fn total_us(&self) -> u64 {
        self.total_us
    }

    /// The time the CPU ran, microseconds.
    pub const fn awake_us(&self) -> u64 {
        self.awake_us
    }

    /// The share of the time asleep, in tenths of a percent (0 before any time was covered).
    pub fn asleep_permille(&self) -> u32 {
        if self.total_us == 0 {
            return 0;
        }
        let asleep = self.total_us - self.awake_us.min(self.total_us);
        u32::try_from(asleep.saturating_mul(1000) / self.total_us).unwrap_or(1000)
    }
}

/// Writes the `get pm` reply: ZephCore's start (`> on asleep 87.3%`), then what this build can
/// count (the time awake and the time covered, in seconds), then the awake window left, if any.
/// `on` is the `powersaving` setting.
pub fn write_stats(
    out: &mut dyn fmt::Write,
    on: bool,
    meter: &SleepMeter,
    window_s: u32,
) -> fmt::Result {
    let pm = meter.asleep_permille();
    write!(
        out,
        "> {} asleep {}.{}% awake {}s of {}s",
        if on { "on" } else { "off" },
        pm / 10,
        pm % 10,
        meter.awake_us() / 1_000_000,
        meter.total_us() / 1_000_000,
    )?;
    if window_s > 0 {
        write!(out, " win {window_s}s")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::string::String;

    fn names(r: Reasons) -> std::vec::Vec<&'static str> {
        r.iter().map(Reason::name).collect()
    }

    /// A policy that may sleep at `t` = the window's end.
    fn idle(t: u64) -> Policy {
        let mut p = Policy::new();
        p.set_enabled(true);
        p.set_radio_busy(false);
        p.open_window(0);
        assert!(!p.may_sleep(t - 1), "window still open");
        p
    }

    #[test]
    fn light_sleep_is_on_by_default_as_in_zephcore() {
        // The maintainers' decision (ZephCore parity); the sensor stays off, as in ZephCore.
        assert!(DEFAULT_ON);
    }

    #[test]
    fn a_new_policy_never_sleeps() {
        let p = Policy::new();
        assert!(!p.may_sleep(0));
        assert!(!p.may_sleep(u64::MAX));
        assert_eq!(names(p.reasons(0)), ["disabled", "radio"]);
    }

    #[test]
    fn the_window_holds_for_ten_minutes_from_boot() {
        let p = idle(AWAKE_WINDOW_MS);
        assert_eq!(names(p.reasons(AWAKE_WINDOW_MS - 1)), ["window"]);
        assert!(p.may_sleep(AWAKE_WINDOW_MS));
        assert_eq!(p.window_remaining_ms(AWAKE_WINDOW_MS), 0);
    }

    #[test]
    fn user_action_reopens_the_window() {
        let mut p = idle(AWAKE_WINDOW_MS);
        let t = AWAKE_WINDOW_MS + 5_000;
        assert!(p.may_sleep(t));
        p.open_window(t);
        assert!(!p.may_sleep(t + AWAKE_WINDOW_MS - 1));
        assert!(p.may_sleep(t + AWAKE_WINDOW_MS));
        assert_eq!(p.window_remaining_s(t + 1_500), 598);
    }

    #[test]
    fn an_earlier_open_never_shortens_the_window() {
        let mut p = Policy::new();
        p.open_window(10_000);
        p.open_window(2_000);
        assert_eq!(p.window_remaining_ms(10_000), AWAKE_WINDOW_MS);
    }

    #[test]
    fn the_window_clock_does_not_overflow() {
        let mut p = Policy::new();
        p.open_window(u64::MAX - 5);
        assert!(p.window_remaining_ms(u64::MAX - 5) > 0);
        assert_eq!(p.window_remaining_s(0), u32::MAX);
    }

    #[test]
    fn each_reason_alone_holds_the_chip_awake() {
        let t = AWAKE_WINDOW_MS;
        let base = idle(t);
        assert!(base.may_sleep(t));

        let mut p = base;
        p.set_enabled(false);
        assert_eq!(names(p.reasons(t)), ["disabled"]);

        let mut p = base;
        p.set_usb_host(true);
        assert_eq!(names(p.reasons(t)), ["usb"]);
        p.set_usb_host(false);
        assert!(p.may_sleep(t));

        let mut p = base;
        p.set_radio_busy(true);
        assert_eq!(names(p.reasons(t)), ["radio"]);
        p.set_radio_busy(false);
        assert!(p.may_sleep(t));

        let mut p = base;
        p.set_maintenance(true);
        assert_eq!(names(p.reasons(t)), ["maintenance"]);
        p.set_maintenance(false);
        assert!(p.may_sleep(t));
    }

    #[test]
    fn reasons_add_up() {
        let mut p = Policy::new();
        p.set_usb_host(true);
        p.set_maintenance(true);
        p.open_window(0);
        assert_eq!(
            names(p.reasons(1)),
            ["disabled", "window", "usb", "radio", "maintenance"]
        );
        assert!(Reasons::NONE.is_empty());
        assert!(!p.reasons(1).is_empty());
    }

    #[test]
    fn the_usb_probe_sees_a_moving_frame_number() {
        let mut u = UsbProbe::new();
        // The first sample cannot tell: a host until proven otherwise.
        assert_eq!(u.sample(100), Probe::Host);
        assert_eq!(u.sample(1_104), Probe::Host);
        // The 11-bit counter wraps.
        assert_eq!(u.sample(0x7ff), Probe::Host);
        assert_eq!(u.sample(3), Probe::Host);
    }

    #[test]
    fn a_frozen_counter_is_rechecked_before_it_means_no_host() {
        let mut u = UsbProbe::new();
        assert_eq!(u.sample(100), Probe::Host);
        // A tick after a sleep reads the frozen value: look again before concluding.
        assert_eq!(u.sample(100), Probe::Recheck);
        // A host that plugged in during the sleep has moved the counter by the second sample.
        assert_eq!(u.sample(107), Probe::Host);
        // No host: frozen across the wait too.
        assert_eq!(u.sample(107), Probe::Recheck);
        assert_eq!(u.sample(107), Probe::Absent);
        // The next tick starts the check over, so a sleep cannot hide a host for long.
        assert_eq!(u.sample(107), Probe::Recheck);
        assert_eq!(u.sample(200), Probe::Host);
        // Bits above the counter are ignored.
        assert_eq!(u.sample(0x8000 | 200), Probe::Recheck);
    }

    #[test]
    fn samples_a_whole_number_of_2048_ms_apart_look_frozen() {
        // The counter has 2048 values: a sample 2048 ms (or 4096 ms, ...) after the last reads the
        // same number on a live bus, which is why the board task samples at 5 s.
        let frame_at = |ms: u32| u16::try_from((1_500 + ms) % 2048).unwrap();
        for gap in [2_048u32, 4_096, 6_144] {
            let mut u = UsbProbe::new();
            assert_eq!(u.sample(frame_at(0)), Probe::Host);
            assert_eq!(u.sample(frame_at(gap)), Probe::Recheck, "gap {gap}");
        }
        let mut u = UsbProbe::new();
        assert_eq!(u.sample(frame_at(0)), Probe::Host);
        assert_eq!(
            u.sample(frame_at(5_000)),
            Probe::Host,
            "5 s is not a multiple"
        );
    }

    #[test]
    fn the_window_ends_exactly_at_its_deadline() {
        let mut p = Policy::new();
        p.open_window(1_000);
        let end = 1_000 + AWAKE_WINDOW_MS;
        assert_eq!(p.window_remaining_ms(end - 1), 1);
        assert_eq!(p.window_remaining_ms(end), 0);
        assert_eq!(p.window_remaining_s(end - 1), 0, "under a second left");
        assert!(p.reasons(end - 1).contains(Reason::Window));
        assert!(!p.reasons(end).contains(Reason::Window));
    }

    #[test]
    fn maintenance_holds_inside_and_after_the_window() {
        let t = AWAKE_WINDOW_MS + 1;
        let mut p = idle(AWAKE_WINDOW_MS);
        p.set_maintenance(true);
        assert_eq!(names(p.reasons(10)), ["window", "maintenance"]);
        assert_eq!(names(p.reasons(t)), ["maintenance"]);
        p.set_maintenance(false);
        assert_eq!(names(p.reasons(10)), ["window"]);
        assert!(p.may_sleep(t));
    }

    #[test]
    fn the_meter_reads_the_share_asleep() {
        let mut m = SleepMeter::new();
        assert_eq!(m.asleep_permille(), 0);
        m.sample(0, 1_000, 240);
        assert_eq!(m.asleep_permille(), 0, "one sample covers no time");
        // 5 s later the CPU ran 0.5 s: 240 000 000 cycles.
        m.sample(5_000_000, 1_000 + 120_000_000, 240);
        assert_eq!((m.total_us(), m.awake_us()), (5_000_000, 500_000));
        assert_eq!(m.asleep_permille(), 900);
        // Awake the whole time.
        m.sample(6_000_000, 1_000 + 120_000_000 + 240_000_000, 240);
        assert_eq!(m.awake_us(), 1_500_000);
        assert_eq!(m.asleep_permille(), 750);
    }

    #[test]
    fn the_meter_survives_a_counter_wrap_and_odd_input() {
        let mut m = SleepMeter::new();
        m.sample(0, u32::MAX - 239, 240);
        // The counter wrapped: 480 cycles = 2 us.
        m.sample(1_000, 240, 240);
        assert_eq!(m.awake_us(), 2);
        // The CPU never ran longer than the time that passed.
        m.sample(1_100, 240 + 240 * 5_000, 240);
        assert_eq!(m.awake_us(), 102);
        // Time going backwards covers nothing; a zero clock does not divide by zero.
        m.sample(500, 0, 0);
        assert_eq!(m.total_us(), 1_100);
    }

    fn reply(on: bool, m: &SleepMeter, win: u32) -> String {
        let mut s = String::new();
        write_stats(&mut s, on, m, win).unwrap();
        s
    }

    #[test]
    fn the_reply_starts_as_zephcores_does() {
        let mut m = SleepMeter::new();
        assert_eq!(reply(true, &m, 0), "> on asleep 0.0% awake 0s of 0s");
        m.sample(0, 0, 240);
        m.sample(100_000_000, 240 * 12_300_000, 240);
        assert_eq!(reply(true, &m, 0), "> on asleep 87.7% awake 12s of 100s");
        assert_eq!(
            reply(false, &m, 540),
            "> off asleep 87.7% awake 12s of 100s win 540s"
        );
        // The window is printed only while it is open, up to its full length.
        assert!(!reply(true, &m, 0).contains("win"));
        assert!(reply(true, &m, 600).ends_with(" win 600s"));
    }
}

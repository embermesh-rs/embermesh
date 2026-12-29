//! The T-Deck's power savings (feature `tdeck-ui`): the pure parts, compiled into the host tests.
//!
//! - **Input polling** ([`poll_ms`], [`ScreenEdges`]): the keyboard is read every
//!   [`POLL_ON_MS`] while the screen is on and every [`POLL_OFF_MS`] while it is off. When the
//!   screen goes off the input task puts the GT911 touch controller to sleep (it is not polled
//!   then, so a touch no longer wakes the screen; keys and the trackball still do) and turns the
//!   keyboard backlight off ([`KB_LIGHT_OFF`], retried by [`KbLightOff`]); when the screen comes
//!   back it wakes the controller and pulses again until it answers ([`TouchSleep`]). A touch
//!   sampled just before the screen went off does not wake it either ([`is_dark_touch`]).
//! - **GPS standby** ([`GpsPower`], [`UBX_PMREQ_STANDBY`], [`ubx_valset_nmea`]): a u-blox
//!   receiver goes to software standby whenever em-app's duty cycle switches the GPS off (checked:
//!   it must fall silent), and is woken and set to 1 Hz with only `GGA` and `RMC` when it switches it on.
//! - **CPU clock** ([`cpu_mhz`]): the build-time choice of the T-Deck's clock.

use em_ui::{InputEvent, TouchPhase};

// ---- input polling --------------------------------------------------------------------------

/// How often the keyboard and the touch panel are read while the screen is on (ms).
pub const POLL_ON_MS: u64 = 15;
/// How often the keyboard is read while the screen is off (ms). The keyboard keeps the last key
/// until it is read, so a slower poll loses no key: the first one after a long idle is seen up
/// to this much later.
pub const POLL_OFF_MS: u64 = 100;

/// The keyboard's poll interval for the screen's state.
pub const fn poll_ms(screen_on: bool) -> u64 {
    if screen_on { POLL_ON_MS } else { POLL_OFF_MS }
}

/// So many polls in a row that failed on the bus itself mean that somebody holds it.
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
const STUCK_POLLS: u8 = 5;

/// Whether the bus of the keyboard and the touch controller is stuck. Each transfer then takes its whole
/// time limit, and the thread with it, so while it is the bus is polled every [`POLL_OFF_MS`] and the touch
/// controller is left out.
///
/// Every error of a poll of the keyboard counts, except a missing acknowledgement: a line that is held does
/// not always end in the time limit, but may also look like another master that has won the bus. Only an
/// answer shows that the bus works, or the missing acknowledgement of a keyboard that is not there: the
/// touch controller may be.
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BusWatch {
    failures: u8,
}

#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
impl BusWatch {
    /// The keyboard was polled. `failed`: with an error that is not a missing acknowledgement.
    pub fn polled(&mut self, failed: bool) {
        self.failures = if failed {
            self.failures.saturating_add(1)
        } else {
            0
        };
    }

    /// Whether the bus is taken for stuck.
    pub fn is_stuck(self) -> bool {
        self.failures >= STUCK_POLLS
    }
}

/// What the input task does when the screen changed since its last look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenEdge {
    /// No change.
    Same,
    /// The screen went off: turn the keyboard light off.
    Off,
    /// The screen came on.
    On,
}

/// Follows the screen's state and reports each change once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenEdges {
    on: bool,
}

impl Default for ScreenEdges {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenEdges {
    /// The screen is on at boot (the splash).
    pub const fn new() -> Self {
        Self { on: true }
    }

    /// The edge from the last state to `on`.
    pub fn update(&mut self, on: bool) -> ScreenEdge {
        let edge = match (self.on, on) {
            (true, false) => ScreenEdge::Off,
            (false, true) => ScreenEdge::On,
            _ => ScreenEdge::Same,
        };
        self.on = on;
        edge
    }
}

/// The keyboard ESP32-C3's backlight command with a duty of 0: the light off. LilyGo's stock
/// keyboard firmware (`examples/Keyboard_ESP32C3/Keyboard_ESP32C3.ino`, `LILYGO_KB_BRIGHTNESS_CMD`
/// 0x01, since 2024-12-25) sets the PWM duty to the next byte. Its `case 0x01` falls through into
/// `case 0x02`, which reads one more byte: with only two bytes sent, that read finds nothing and
/// the Alt+B default stays. Older keyboard firmware ignores the write. The firmware has no read
/// back of the light's state and handles Alt+B itself, so the light is not turned on again when
/// the screen wakes: Alt+B lights it.
pub const KB_LIGHT_OFF: [u8; 2] = [0x01, 0x00];

/// Tries of [`KB_LIGHT_OFF`] per screen-off: a keyboard that is not there gets no more.
pub const KB_LIGHT_TRIES: u8 = 5;
/// The time between them (ms).
pub const KB_LIGHT_RETRY_MS: u64 = 1_000;

/// The keyboard light's switch-off when the screen goes off: tried again while the screen stays
/// off if the write fails, at most [`KB_LIGHT_TRIES`] times.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KbLightOff {
    tries_left: u8,
    next_ms: u64,
}

impl KbLightOff {
    /// Follows the screen: off asks for the command from `now_ms` on, on drops what is pending
    /// (Alt+B may light the keyboard again).
    pub fn screen(&mut self, edge: ScreenEdge, now_ms: u64) {
        match edge {
            ScreenEdge::Off => {
                *self = Self {
                    tries_left: KB_LIGHT_TRIES,
                    next_ms: now_ms,
                }
            }
            ScreenEdge::On => self.done(),
            ScreenEdge::Same => {}
        }
    }

    /// Whether to send the command now; a `true` counts as a try. Report success with
    /// [`KbLightOff::done`].
    pub fn due(&mut self, now_ms: u64) -> bool {
        if self.tries_left == 0 || now_ms < self.next_ms {
            return false;
        }
        self.tries_left -= 1;
        self.next_ms = now_ms.saturating_add(KB_LIGHT_RETRY_MS);
        true
    }

    /// The keyboard took the command (or it is not wanted any more).
    pub fn done(&mut self) {
        self.tries_left = 0;
    }
}

/// Whether `ev` is the start of a touch that reaches the UI only after the screen went dark: the
/// T-Deck drops it, since a `Down` would wake the screen (the UI keeps that for a touch panel
/// that stays on in the dark). The rest of a gesture wakes nothing and goes through.
pub fn is_dark_touch(ev: &InputEvent, screen_on: bool) -> bool {
    let down = matches!(
        ev,
        InputEvent::Touch {
            phase: TouchPhase::Down,
            ..
        }
    );
    down && !screen_on
}

/// The GT911's command register and its sleep command (Goodix GT911 Programming Guide, "Sleep
/// mode and wakeup": the host writes 0x05 to 0x8040 with INT driven low first; GT911 datasheet
/// Rev.09: about 8 mA in Normal mode, 3.3 mA in Green mode, 70 to 120 uA asleep).
pub const GT911_SLEEP: [u8; 3] = [0x80, 0x40, 0x05];
/// How long INT is driven high to wake the GT911 (Programming Guide: 2 to 5 ms).
pub const GT911_WAKE_PULSE_MS: u64 = 3;
/// The shortest time from the sleep command to the wake pulse (Programming Guide: longer than
/// 58 ms), with a margin.
pub const GT911_MIN_SLEEP_MS: u64 = 60;

/// Failed reads after a wake pulse before the next one. At the screen-on poll rate that is about
/// 75 ms, longer than the controller needs to come up.
pub const GT911_WAKE_FAILS: u8 = 5;
/// Pulses sent that close together; after them, one every [`GT911_WAKE_FAILS_SLOW`] reads.
pub const GT911_WAKE_FAST_PULSES: u8 = 4;
/// Failed reads between the later pulses (about 3 s): each pulse blocks the input task's executor
/// for [`GT911_WAKE_PULSE_MS`], too much to repeat all the time for a controller that is gone.
pub const GT911_WAKE_FAILS_SLOW: u8 = 200;

/// The time between sleep commands to a controller that may be asleep already (ms).
pub const GT911_SLEEP_RETRY_MS: u64 = 1_000;

/// The touch controller's sleep, as the input task drives it. A wake pulse has no answer, and it
/// can be missed, so the controller counts as awake only once it answers with its ID again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TouchSleep {
    /// Awake: polled.
    #[default]
    Awake,
    /// The sleep command went out at this time (ms).
    Asleep(u64),
    /// The sleep command failed (last tried at this time, ms) on a controller that had not
    /// answered its last wake: it may be asleep or awake. Not polled, and the command is tried
    /// again; a wake pulses it as if it slept.
    Unsure(u64),
    /// A wake pulse went out and the controller has not answered since.
    Waking {
        /// Pulses sent (stops counting at [`GT911_WAKE_FAST_PULSES`]).
        pulses: u8,
        /// Failed reads since the last pulse.
        fails: u8,
    },
}

impl TouchSleep {
    /// The screen is off: whether to send the sleep command now. Report the result with
    /// [`TouchSleep::sleep_sent`].
    pub fn sleep_due(&self, now_ms: u64) -> bool {
        match *self {
            Self::Asleep(_) => false,
            Self::Unsure(at) => now_ms.saturating_sub(at) >= GT911_SLEEP_RETRY_MS,
            Self::Awake | Self::Waking { .. } => true,
        }
    }

    /// The sleep command went out at `now_ms` (`ok`), or the controller did not take it: an awake
    /// one then stays awake (and polled).
    pub fn sleep_sent(&mut self, ok: bool, now_ms: u64) {
        *self = match *self {
            _ if ok => Self::Asleep(now_ms),
            Self::Awake => Self::Awake,
            _ => Self::Unsure(now_ms),
        };
    }

    /// The screen is on: whether to send a wake pulse now. Not before [`GT911_MIN_SLEEP_MS`] have
    /// passed since the sleep command; ask again at the next poll.
    pub fn wake(&mut self, now_ms: u64) -> bool {
        match *self {
            Self::Asleep(at) | Self::Unsure(at)
                if now_ms.saturating_sub(at) >= GT911_MIN_SLEEP_MS =>
            {
                *self = Self::Waking {
                    pulses: 1,
                    fails: 0,
                };
                true
            }
            _ => false,
        }
    }

    /// The controller answered with its ID after the wake pulse: it is awake.
    pub fn answered(&mut self) {
        *self = Self::Awake;
    }

    /// It did not (a failed read, or zeros while it comes up): whether to send another pulse now.
    pub fn no_answer(&mut self) -> bool {
        let Self::Waking { pulses, fails } = self else {
            return false;
        };
        *fails += 1;
        let limit = if *pulses < GT911_WAKE_FAST_PULSES {
            GT911_WAKE_FAILS
        } else {
            GT911_WAKE_FAILS_SLOW
        };
        if *fails < limit {
            return false;
        }
        *fails = 0;
        *pulses = (*pulses + 1).min(GT911_WAKE_FAST_PULSES);
        true
    }
}

// ---- GPS standby ----------------------------------------------------------------------------

/// The 8-bit Fletcher checksum of a UBX frame over class, id, length and payload, which are
/// `frame[2..end]` (u-blox M10 SPG 5.10 Interface description UBX-21035062, §3.4 "UBX checksum").
const fn ubx_checksum(frame: &[u8], end: usize) -> (u8, u8) {
    let (mut a, mut b) = (0u8, 0u8);
    let mut i = 2;
    while i < end {
        a = a.wrapping_add(frame[i]);
        b = b.wrapping_add(a);
        i += 1;
    }
    (a, b)
}

/// UBX-RXM-PMREQ (0x02 0x41, the 16-byte version 0; Interface description §3.16.6): duration 0
/// (until a wake-up signal), flags `backup` and `force` (the MAX-M10S Integration manual
/// UBX-20053088, §3.6.3.2: the force flag must be set to enter software standby), wake-up
/// source `uartrx` (bit 3: any edge on the module's RX line). The standby clears the receiver's
/// RAM configuration; the module keeps its time and orbits for a hot start.
pub const UBX_PMREQ_STANDBY: [u8; 24] = {
    let mut f = [0u8; 24];
    f[0] = 0xB5;
    f[1] = 0x62;
    f[2] = 0x02;
    f[3] = 0x41;
    f[4] = 16;
    // version 0, reserved, duration 0 (bytes 6..14 stay 0); flags at 14, wakeupSources at 18.
    f[14] = 0x06;
    f[18] = 0x08;
    let (a, b) = ubx_checksum(&f, 22);
    f[22] = a;
    f[23] = b;
    f
};

/// How long a module has after [`UBX_PMREQ_STANDBY`] before it must be silent (ms): the burst of
/// sentences under way may still end. At 9600 baud that takes up to about half a second (some 500
/// bytes with every default sentence on); taking it for an awake module would send the command
/// again, and its edges would wake a module that just fell asleep.
pub const fn standby_settle_ms(baud: u32) -> u64 {
    if baud <= 9_600 { 800 } else { 300 }
}

/// What wakes the module from software standby: any edge on its RX line. The bytes are 0xFF, so
/// each carries only its start bit: a module that is already awake reads them as noise between
/// sentences.
pub const GPS_WAKE: [u8; 4] = [0xFF; 4];

/// CFG-RATE-MEAS (U2, ms between measurements) and CFG-RATE-NAV (U2, measurements per
/// solution) (Interface description §4.9.17).
const CFG_RATE_MEAS: u32 = 0x3021_0001;
const CFG_RATE_NAV: u32 = 0x3021_0002;
/// The CFG-MSGOUT-NMEA_ID_*_UART1 keys (U1, output rate per solution; Interface description
/// §4.9.11), with whether the sentence stays on. The node reads only `GGA` and `RMC`
/// (`embermesh::gps::nmea`); `GSV` stays on in the bench builds for their sky summary.
const NMEA_UART1: [(u32, Nmea); 9] = [
    (0x2091_00bb, Nmea::On),  // GGA
    (0x2091_00ac, Nmea::On),  // RMC
    (0x2091_00c5, Nmea::Gsv), // GSV
    (0x2091_00c0, Nmea::Off), // GSA
    (0x2091_00ca, Nmea::Off), // GLL
    (0x2091_00b1, Nmea::Off), // VTG
    (0x2091_00b6, Nmea::Off), // GNS
    (0x2091_00d4, Nmea::Off), // GST
    (0x2091_00d9, Nmea::Off), // ZDA
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Nmea {
    On,
    Off,
    Gsv,
}

/// The length of [`ubx_valset_nmea`]'s frame: header 6, VALSET header 4, two U2 items of 6 bytes,
/// nine U1 items of 5 bytes, checksum 2.
pub const UBX_VALSET_LEN: usize = 6 + 4 + 2 * 6 + NMEA_UART1.len() * 5 + 2;

/// UBX-CFG-VALSET (0x06 0x8a, version 0; Interface description §3.10.5) to the RAM layer only
/// (layers bit 0): one solution a second ([`CFG_RATE_MEAS`] 1000 ms, [`CFG_RATE_NAV`] 1) and
/// only `GGA` and `RMC` on UART1 (plus `GSV` with `gsv`). The RAM layer is lost at every standby
/// and power cycle, so the module's own saved settings are never changed; it is sent again after
/// each wake.
pub const fn ubx_valset_nmea(gsv: bool) -> [u8; UBX_VALSET_LEN] {
    let mut f = [0u8; UBX_VALSET_LEN];
    let payload = UBX_VALSET_LEN - 8;
    f[0] = 0xB5;
    f[1] = 0x62;
    f[2] = 0x06;
    f[3] = 0x8A;
    f[4] = payload as u8;
    f[5] = (payload >> 8) as u8;
    // version 0, layers RAM, reserved.
    f[7] = 0x01;
    let mut at = 10;
    let rate: [(u32, u16); 2] = [(CFG_RATE_MEAS, 1000), (CFG_RATE_NAV, 1)];
    let mut i = 0;
    while i < rate.len() {
        let k = rate[i].0.to_le_bytes();
        let v = rate[i].1.to_le_bytes();
        f[at] = k[0];
        f[at + 1] = k[1];
        f[at + 2] = k[2];
        f[at + 3] = k[3];
        f[at + 4] = v[0];
        f[at + 5] = v[1];
        at += 6;
        i += 1;
    }
    let mut i = 0;
    while i < NMEA_UART1.len() {
        let (key, on) = NMEA_UART1[i];
        let k = key.to_le_bytes();
        f[at] = k[0];
        f[at + 1] = k[1];
        f[at + 2] = k[2];
        f[at + 3] = k[3];
        f[at + 4] = match on {
            Nmea::On => 1,
            Nmea::Off => 0,
            Nmea::Gsv => gsv as u8,
        };
        at += 5;
        i += 1;
    }
    let (a, b) = ubx_checksum(&f, UBX_VALSET_LEN - 2);
    f[UBX_VALSET_LEN - 2] = a;
    f[UBX_VALSET_LEN - 1] = b;
    f
}

/// Finds the module's answer to a UBX-CFG-VALSET in its output: UBX-ACK-ACK (0x05 0x01) or
/// UBX-ACK-NAK (0x05 0x00) with the class and id 0x06 0x8a (Interface description §3.9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AckScan {
    last: [u8; 8],
}

impl AckScan {
    /// Takes one received byte; `Some(true)` on an ACK of a VALSET, `Some(false)` on a NAK.
    pub fn feed(&mut self, b: u8) -> Option<bool> {
        self.last.copy_within(1.., 0);
        self.last[7] = b;
        match self.last {
            [0xB5, 0x62, 0x05, id @ (0x00 | 0x01), 0x02, 0x00, 0x06, 0x8A] => Some(id == 0x01),
            _ => None,
        }
    }
}

/// What the GPS port knows of the module's power state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Module {
    /// Not heard from (no probe yet, or it found no module).
    #[default]
    Unknown,
    /// Running.
    Awake,
    /// In software standby: a PMREQ went out, and nothing was heard from the module since.
    Asleep,
}

/// What a switch-on does to the module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeStep {
    /// Nothing: not a u-blox module (its power is not managed).
    Nothing,
    /// Send the configuration (1 Hz, `GGA` and `RMC`).
    Configure,
    /// Send [`GPS_WAKE`], wait for the module's first sentence, then the configuration.
    WakeThenConfigure,
}

/// The u-blox module's software standby, as the GPS port drives it: a PMREQ at each switch-off
/// of the duty cycle, the wake and the configuration at each switch-on. Other modules (no
/// MON-VER answer) keep running as before: the port only closes their UART.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpsPower {
    ublox: bool,
    module: Module,
}

impl GpsPower {
    /// Nothing known yet.
    pub const fn new() -> Self {
        Self {
            ublox: false,
            module: Module::Unknown,
        }
    }

    /// The probe heard the module; `ublox` when it answered MON-VER.
    pub fn found(&mut self, ublox: bool) {
        self.ublox = ublox;
        self.module = Module::Awake;
    }

    /// The module's state as last known.
    pub fn module(&self) -> Module {
        self.module
    }

    /// Whether the module's power is managed (a u-blox that answered MON-VER).
    pub fn managed(&self) -> bool {
        self.ublox
    }

    /// The GPS is switched on: what to send. The module counts as awake from here.
    pub fn switch_on(&mut self) -> WakeStep {
        if !self.ublox {
            return WakeStep::Nothing;
        }
        let step = if self.module == Module::Asleep {
            WakeStep::WakeThenConfigure
        } else {
            WakeStep::Configure
        };
        self.module = Module::Awake;
        step
    }

    /// The GPS is switched off: whether to send [`UBX_PMREQ_STANDBY`]. Report the result with
    /// [`GpsPower::standby_sent`].
    pub fn switch_off(&self) -> bool {
        self.ublox && self.module != Module::Asleep
    }

    /// The PMREQ went out completely (`true`) or could not be sent (the UART refused).
    pub fn standby_sent(&mut self, ok: bool) {
        if ok {
            self.module = Module::Asleep;
        }
    }

    /// The module still sends after the PMREQ: it is not in standby. The next
    /// [`GpsPower::switch_off`] asks for the PMREQ again.
    pub fn still_sending(&mut self) {
        self.module = Module::Awake;
    }
}

// ---- CPU clock ------------------------------------------------------------------------------

/// The T-Deck's CPU clock when the build sets none (MHz): the chip's maximum, as before the
/// setting existed. Measured on a T-Deck, 160 MHz draws a full 320x240 frame in about 100 ms
/// instead of 78 ms and verifies an Ed25519 signature in 36 ms instead of 24 ms. The full redraw
/// on every screen change is slower enough to notice, so the default stays at 240 until that
/// trade is chosen; `EM_TDECK_CPU_MHZ=160` builds the slower, lower-power image.
pub const CPU_MHZ_DEFAULT: u32 = 240;

/// The CPU clock for the build-time setting `EM_TDECK_CPU_MHZ` (80, 160 or 240; unset: the
/// default). Any other value stops the build. esp-hal 1.2 sets the clock only at init
/// (`esp_hal::Config::with_cpu_clock`), and esp-radio needs at least 80 MHz for WiFi and BLE
/// (`esp-radio` 1.0.0-beta.1, `MIN_CLOCK`), which every choice meets.
pub const fn cpu_mhz(setting: Option<&str>) -> u32 {
    match setting {
        None => CPU_MHZ_DEFAULT,
        Some(s) => match s.as_bytes() {
            b"80" => 80,
            b"160" => 160,
            b"240" => 240,
            _ => panic!("EM_TDECK_CPU_MHZ must be 80, 160 or 240"),
        },
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::vec::Vec;

    use super::*;

    fn checksum_ok(f: &[u8]) -> bool {
        let n = f.len();
        let (a, b) = ubx_checksum(f, n - 2);
        f[n - 2] == a && f[n - 1] == b
    }

    #[test]
    fn a_bus_is_stuck_after_some_failures_in_a_row_until_it_works() {
        let mut bus = BusWatch::default();
        assert!(!bus.is_stuck());
        for _ in 0..3 {
            for _ in 1..STUCK_POLLS {
                bus.polled(true);
                assert!(!bus.is_stuck());
            }
            // One that works in between, and it starts anew.
            bus.polled(false);
        }
        // For far longer than the counter goes.
        for n in 1..=1_000u32 {
            bus.polled(true);
            assert_eq!(bus.is_stuck(), n >= u32::from(STUCK_POLLS));
        }
        bus.polled(false);
        assert!(!bus.is_stuck());
    }

    #[test]
    fn an_absent_keyboard_is_no_stuck_bus() {
        let mut bus = BusWatch::default();
        for _ in 0..1_000 {
            bus.polled(false);
            assert!(!bus.is_stuck());
        }
    }

    #[test]
    fn poll_rates_follow_the_screen() {
        assert_eq!(poll_ms(true), 15);
        assert_eq!(poll_ms(false), 100);
        assert!(POLL_OFF_MS > POLL_ON_MS);
    }

    #[test]
    fn screen_edges_report_each_change_once() {
        let mut e = ScreenEdges::new();
        assert_eq!(e.update(true), ScreenEdge::Same, "on at boot");
        assert_eq!(e.update(false), ScreenEdge::Off);
        assert_eq!(e.update(false), ScreenEdge::Same);
        assert_eq!(e.update(true), ScreenEdge::On);
        assert_eq!(e.update(true), ScreenEdge::Same);
        assert_eq!(e.update(false), ScreenEdge::Off);
        assert_eq!(ScreenEdges::default(), ScreenEdges::new());
    }

    #[test]
    fn touch_wake_keeps_the_minimum_sleep() {
        let asleep = TouchSleep::Asleep(1000);
        let mut t = asleep;
        // 10: a clock that reads earlier than the sleep (never, but no underflow).
        for early in [10, 1000, 1010, 1000 + GT911_MIN_SLEEP_MS - 1] {
            assert!(!t.wake(early), "{early}");
            assert_eq!(t, asleep);
        }
        assert!(t.wake(1000 + GT911_MIN_SLEEP_MS));
        assert!(
            !t.wake(50_000),
            "one pulse; the next only after failed reads"
        );
        assert!(GT911_MIN_SLEEP_MS > 58);
        assert!((2..=5).contains(&GT911_WAKE_PULSE_MS));
        // An awake controller is never pulsed.
        let mut t = TouchSleep::default();
        assert!(!t.wake(50_000) && !t.no_answer());
        assert_eq!(t, TouchSleep::Awake);
    }

    #[test]
    fn touch_counts_as_awake_only_when_it_answers() {
        let mut t = TouchSleep::Asleep(0);
        assert!(t.wake(100));
        assert_ne!(t, TouchSleep::Awake, "the pulse alone proves nothing");
        // Slow to come up: a few failed reads, no second pulse.
        for _ in 0..GT911_WAKE_FAILS - 1 {
            assert!(!t.no_answer());
        }
        t.answered();
        assert_eq!(t, TouchSleep::Awake);
        // Asleep again: the counts start over.
        t = TouchSleep::Asleep(1000);
        assert!(t.wake(2000));
        assert_eq!(
            t,
            TouchSleep::Waking {
                pulses: 1,
                fails: 0
            }
        );
    }

    #[test]
    fn a_missed_touch_wake_is_pulsed_again_for_ever() {
        let mut t = TouchSleep::Asleep(0);
        assert!(t.wake(100));
        // The failed reads between one pulse and the next.
        let mut gaps = Vec::new();
        let mut reads = 0u32;
        for _ in 0..2_000 {
            reads += 1;
            if t.no_answer() {
                gaps.push(reads);
                reads = 0;
            }
        }
        let fast = u32::from(GT911_WAKE_FAILS);
        let slow = u32::from(GT911_WAKE_FAILS_SLOW);
        assert_eq!(gaps[..3], [fast; 3]);
        assert!(gaps.len() > 10 && gaps[3..].iter().all(|&g| g == slow));
        // It can still come back.
        t.answered();
        assert_eq!(t, TouchSleep::Awake);
    }

    #[test]
    fn a_failed_sleep_while_waking_stays_pending_and_the_next_wake_pulses() {
        // Awake: each tick tries, a failure leaves it awake.
        let mut t = TouchSleep::Awake;
        assert!(t.sleep_due(0));
        t.sleep_sent(false, 0);
        assert_eq!(t, TouchSleep::Awake);
        assert!(t.sleep_due(0));
        // The screen goes off again before the controller answered the wake.
        let mut t = TouchSleep::Asleep(0);
        assert!(!t.sleep_due(1_000_000), "asleep: nothing to send");
        assert!(t.wake(100));
        assert!(t.sleep_due(200));
        t.sleep_sent(false, 200);
        assert_eq!(t, TouchSleep::Unsure(200));
        // Tried again, spaced, for as long as the screen is off.
        for i in 0..50 {
            let at = 200 + i * GT911_SLEEP_RETRY_MS;
            assert!(!t.sleep_due(at + GT911_SLEEP_RETRY_MS - 1));
            assert!(t.sleep_due(at + GT911_SLEEP_RETRY_MS));
            t.sleep_sent(false, at + GT911_SLEEP_RETRY_MS);
        }
        // Screen on without a sleep command that worked: still pulsed, after the minimum sleep.
        let mut on = t;
        let TouchSleep::Unsure(at) = t else {
            panic!("{t:?}")
        };
        assert!(!on.wake(at + GT911_MIN_SLEEP_MS - 1));
        assert!(on.wake(at + GT911_MIN_SLEEP_MS));
        for _ in 0..GT911_WAKE_FAILS - 1 {
            assert!(!on.no_answer());
        }
        assert!(on.no_answer(), "and pulsed again until it answers");
        on.answered();
        assert_eq!(on, TouchSleep::Awake);
        // Or a retry works: asleep, and woken as usual.
        t.sleep_sent(true, 100_000);
        assert_eq!(t, TouchSleep::Asleep(100_000));
        assert!(t.wake(100_000 + GT911_MIN_SLEEP_MS));
    }

    #[test]
    fn a_failed_light_off_is_tried_again_a_few_times() {
        let mut l = KbLightOff::default();
        assert!(!l.due(0), "nothing asked");
        l.screen(ScreenEdge::Off, 500);
        // A missing keyboard: the tries are spaced, then it stops until the next screen-off.
        let mut at = Vec::new();
        for now in 500..60_000 {
            l.screen(ScreenEdge::Same, now);
            if l.due(now) {
                at.push(now);
            }
        }
        assert_eq!(at, [500, 1_500, 2_500, 3_500, 4_500]);
        assert_eq!(at.len(), usize::from(KB_LIGHT_TRIES));
        // Taken at the second try: no more.
        l.screen(ScreenEdge::Off, 70_000);
        assert!(l.due(70_000));
        assert!(l.due(71_000));
        l.done();
        assert!(!l.due(90_000));
        // The screen came on: the pending retry is dropped.
        l.screen(ScreenEdge::Off, 100_000);
        assert!(l.due(100_000));
        l.screen(ScreenEdge::On, 100_500);
        assert!(!l.due(200_000));
    }

    #[test]
    fn only_a_down_in_the_dark_is_dropped() {
        let touch = |phase| InputEvent::Touch { x: 5, y: 5, phase };
        assert!(is_dark_touch(&touch(TouchPhase::Down), false));
        assert!(!is_dark_touch(&touch(TouchPhase::Down), true));
        for ev in [
            touch(TouchPhase::Move),
            touch(TouchPhase::Up),
            InputEvent::Click,
            InputEvent::Ball { dx: 1, dy: 0 },
        ] {
            assert!(!is_dark_touch(&ev, false), "{ev:?}");
        }
    }

    #[test]
    fn device_commands() {
        assert_eq!(KB_LIGHT_OFF, [0x01, 0x00]);
        assert_eq!(GT911_SLEEP, [0x80, 0x40, 0x05]);
    }

    #[test]
    fn pmreq_is_the_software_standby_frame() {
        let f = UBX_PMREQ_STANDBY;
        assert_eq!(f[..6], [0xB5, 0x62, 0x02, 0x41, 0x10, 0x00]);
        // version 0, reserved, duration 0 (until a wake-up signal).
        assert_eq!(f[6..14], [0; 8]);
        // flags: backup and force; wake-up: uartrx.
        assert_eq!(u32::from_le_bytes([f[14], f[15], f[16], f[17]]), 0b110);
        assert_eq!(u32::from_le_bytes([f[18], f[19], f[20], f[21]]), 1 << 3);
        assert!(checksum_ok(&f));
        // Checksum worked by hand over 02 41 10 00 .. 06 .. 08.
        assert_eq!(f[22..], [0x61, 0x6B]);
    }

    #[test]
    fn standby_settle_outlasts_a_burst() {
        for baud in crate::pure::gps_probe::BAUDS {
            // 500 bytes of ten bits each.
            let burst_ms = 500 * 10 * 1000 / u64::from(baud);
            assert!(standby_settle_ms(baud) > burst_ms + 100, "{baud}");
        }
        assert_eq!(standby_settle_ms(9_600), 800);
        assert_eq!(standby_settle_ms(38_400), 300);
    }

    #[test]
    fn valset_sets_1hz_and_only_gga_and_rmc() {
        for gsv in [false, true] {
            let f = ubx_valset_nmea(gsv);
            assert_eq!(f[..4], [0xB5, 0x62, 0x06, 0x8A]);
            let len = usize::from(u16::from_le_bytes([f[4], f[5]]));
            assert_eq!(len, f.len() - 8);
            assert_eq!(
                f[6..10],
                [0x00, 0x01, 0x00, 0x00],
                "version 0, RAM layer only"
            );
            assert!(checksum_ok(&f));
            // Walk the items by the key's size bits (28..30: 1 = one bit in a byte, 2 = one
            // byte, 3 = two bytes).
            let mut at = 10;
            let mut items = Vec::new();
            while at < f.len() - 2 {
                let key = u32::from_le_bytes([f[at], f[at + 1], f[at + 2], f[at + 3]]);
                let size = match (key >> 28) & 0x7 {
                    1 | 2 => 1,
                    3 => 2,
                    s => panic!("size {s}"),
                };
                let v = if size == 1 {
                    u16::from(f[at + 4])
                } else {
                    u16::from_le_bytes([f[at + 4], f[at + 5]])
                };
                items.push((key, v));
                at += 4 + size;
            }
            assert_eq!(at, f.len() - 2);
            let get = |k: u32| items.iter().find(|(key, _)| *key == k).map(|(_, v)| *v);
            assert_eq!(get(0x3021_0001), Some(1000), "CFG-RATE-MEAS 1 s");
            assert_eq!(get(0x3021_0002), Some(1), "CFG-RATE-NAV");
            assert_eq!(get(0x2091_00bb), Some(1), "GGA");
            assert_eq!(get(0x2091_00ac), Some(1), "RMC");
            assert_eq!(get(0x2091_00c5), Some(u16::from(gsv)), "GSV");
            for off in [
                0x2091_00c0,
                0x2091_00ca,
                0x2091_00b1,
                0x2091_00b6,
                0x2091_00d4,
                0x2091_00d9,
            ] {
                assert_eq!(get(off), Some(0), "{off:#x}");
            }
            assert_eq!(items.len(), 11);
        }
    }

    #[test]
    fn ack_scan_finds_ack_and_nak_of_valset_only() {
        let ack = [0xB5, 0x62, 0x05, 0x01, 0x02, 0x00, 0x06, 0x8A, 0x98, 0xC1];
        let nak = [0xB5, 0x62, 0x05, 0x00, 0x02, 0x00, 0x06, 0x8A, 0x97, 0xBC];
        let other = [0xB5, 0x62, 0x05, 0x01, 0x02, 0x00, 0x06, 0x8B, 0x99, 0xC2];
        let run = |bytes: &[u8]| {
            let mut s = AckScan::default();
            let noise = b"$GNGGA,,,,*00\r\n";
            noise.iter().chain(bytes).filter_map(|&b| s.feed(b)).next()
        };
        assert_eq!(run(&ack), Some(true));
        assert_eq!(run(&nak), Some(false));
        assert_eq!(run(&other), None);
        assert_eq!(run(&[]), None);
    }

    #[test]
    fn gps_power_standby_and_wake() {
        let mut p = GpsPower::new();
        assert_eq!(p.module(), Module::Unknown);
        // Nothing found: never managed.
        assert!(!p.switch_off());
        assert_eq!(p.switch_on(), WakeStep::Nothing);
        // A u-blox found awake at boot, GPS off: standby at once.
        p.found(true);
        assert!(p.managed());
        assert!(p.switch_off());
        p.standby_sent(true);
        assert_eq!(p.module(), Module::Asleep);
        // A second switch-off sends nothing.
        assert!(!p.switch_off());
        // Wake: the wake bytes first, then the configuration.
        assert_eq!(p.switch_on(), WakeStep::WakeThenConfigure);
        assert_eq!(p.module(), Module::Awake);
        // A failed PMREQ leaves it awake: the next switch-on only configures.
        assert!(p.switch_off());
        p.standby_sent(false);
        assert_eq!(p.module(), Module::Awake);
        assert_eq!(p.switch_on(), WakeStep::Configure);
        // A PMREQ the module did not take (it still sends): awake, so it is asked again, and a
        // switch-on configures it without a wake.
        assert!(p.switch_off());
        p.standby_sent(true);
        p.still_sending();
        assert_eq!(p.module(), Module::Awake);
        assert!(p.switch_off(), "sent again");
        p.standby_sent(true);
        assert!(!p.switch_off());
        p.still_sending();
        assert_eq!(p.switch_on(), WakeStep::Configure);
        // GPS on at boot (found awake): the first switch-on configures without a wake.
        let mut q = GpsPower::new();
        q.found(true);
        assert_eq!(q.switch_on(), WakeStep::Configure);
    }

    #[test]
    fn other_modules_are_left_alone() {
        let mut p = GpsPower::new();
        p.found(false);
        assert!(!p.managed());
        assert!(!p.switch_off());
        assert_eq!(p.switch_on(), WakeStep::Nothing);
        assert_eq!(p.module(), Module::Awake);
    }

    #[test]
    fn cpu_clock_setting() {
        assert_eq!(cpu_mhz(None), CPU_MHZ_DEFAULT);
        assert_eq!(cpu_mhz(Some("80")), 80);
        assert_eq!(cpu_mhz(Some("160")), 160);
        assert_eq!(cpu_mhz(Some("240")), 240);
        assert!([80, 160, 240].contains(&CPU_MHZ_DEFAULT));
    }

    #[test]
    #[should_panic(expected = "80, 160 or 240")]
    fn cpu_clock_refuses_other_values() {
        let _ = cpu_mhz(Some("120"));
    }

    #[test]
    #[should_panic(expected = "80, 160 or 240")]
    fn cpu_clock_refuses_an_empty_value() {
        let _ = cpu_mhz(Some(""));
    }
}

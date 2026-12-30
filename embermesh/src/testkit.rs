//! Test doubles for roles: heapless, no alloc, deterministic.
//!
//! Available under `cfg(test)` and the `testkit` feature. Fields are public so a test can set
//! up inputs and inspect outputs directly.

use core::cell::Cell;

use heapless::{Deque, Vec};
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::dispatcher::Env;
use meshcore::radio::{Radio, RxMeta, TxOutcome, TxStartError};
use meshcore::rng::Rng;
use meshcore::time::{ClockError, MillisClock, RtcClock, TimeSource};

use crate::board::Board;
use crate::effects::ModemConfig;
use crate::link::{CompanionLink, Console, Frame, LinkBusy, LinkEvent, LinkTrust};
use crate::radio_ctl::{CadPrefs, CadVisit, RadioCtl};
use crate::role::Sys;
use crate::tx_guard::TxGate;

/// A millisecond clock a test sets by hand.
#[derive(Debug, Default)]
pub struct ManualClock(pub Cell<u32>);

impl ManualClock {
    /// A clock at 0 ms.
    pub const fn new() -> Self {
        Self(Cell::new(0))
    }

    /// Sets the time (wrapping ms).
    pub fn set(&self, ms: u32) {
        self.0.set(ms);
    }

    /// Advances the time, wrapping.
    pub fn advance(&self, ms: u32) {
        self.0.set(self.0.get().wrapping_add(ms));
    }
}

impl MillisClock for ManualClock {
    fn millis(&self) -> u32 {
        self.0.get()
    }
}

/// A wall clock that holds whatever it was last set to (UNIX seconds).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ManualRtc(pub u32);

impl RtcClock for ManualRtc {
    fn now(&self) -> u32 {
        self.0
    }
    fn set(&mut self, t: u32, _src: TimeSource) -> Result<(), ClockError> {
        self.0 = t;
        Ok(())
    }
}

/// xorshift64 random source. Not cryptographic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XorShiftRng(pub u64);

impl XorShiftRng {
    fn next_u64(&mut self) -> u64 {
        // A zero state would stay zero forever.
        let mut x = if self.0 == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            self.0
        };
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

impl Rng for XorShiftRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for chunk in dest.chunks_mut(8) {
            let b = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&b[..chunk.len()]);
        }
    }
}

/// A companion link backed by queues. A frame is refused ([`LinkBusy`]) while disconnected,
/// while `tx` is full, or when it exceeds [`Frame`].
#[derive(Debug)]
pub struct QueueLink<const N: usize> {
    /// Frames the app "sent" to the role; the role reads them with `try_recv`.
    pub rx: Deque<Frame, N>,
    /// Frames the role sent; the test drains them.
    pub tx: Deque<Frame, N>,
    /// Whether a client is connected.
    pub connected: bool,
    /// Pending connection events.
    pub events: Deque<LinkEvent, 4>,
    /// Times the role called [`CompanionLink::sync_finished`].
    pub sync_finished: u32,
    /// The trust [`CompanionLink::try_recv_with_trust`] reports (a TCP link is untrusted).
    pub trust: LinkTrust,
    /// A second, untrusted client on the same fan-out (a TCP app): while true, every frame
    /// sent with [`CompanionLink::try_send`] is copied to [`tcp_tx`](Self::tcp_tx), and frames
    /// sent with [`CompanionLink::try_send_trusted`] are not.
    pub tcp_listening: bool,
    /// What the untrusted client received.
    pub tcp_tx: Deque<Frame, N>,
}

impl<const N: usize> Default for QueueLink<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> QueueLink<N> {
    /// A disconnected link with empty queues.
    pub const fn new() -> Self {
        Self {
            rx: Deque::new(),
            tx: Deque::new(),
            connected: false,
            events: Deque::new(),
            sync_finished: 0,
            trust: LinkTrust::Trusted,
            tcp_listening: false,
            tcp_tx: Deque::new(),
        }
    }

    /// Connects and queues [`LinkEvent::Connected`].
    pub fn connect(&mut self) {
        self.connected = true;
        let _ = self.events.push_back(LinkEvent::Connected);
    }

    /// Disconnects and queues [`LinkEvent::Disconnected`].
    pub fn disconnect(&mut self) {
        self.connected = false;
        let _ = self.events.push_back(LinkEvent::Disconnected);
    }

    /// Queues a frame for the role to receive; false if `rx` is full or the frame too long.
    pub fn push_rx(&mut self, frame: &[u8]) -> bool {
        match Frame::from_slice(frame) {
            Ok(f) => self.rx.push_back(f).is_ok(),
            Err(_) => false,
        }
    }

    /// Takes the oldest frame the role sent.
    pub fn pop_tx(&mut self) -> Option<Frame> {
        self.tx.pop_front()
    }
}

impl<const N: usize> CompanionLink for QueueLink<N> {
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn is_write_busy(&self) -> bool {
        !self.connected || self.tx.is_full()
    }
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        if self.is_write_busy() {
            return Err(LinkBusy);
        }
        let f = Frame::from_slice(frame).map_err(|_| LinkBusy)?;
        if self.tcp_listening {
            // The untrusted client drops what it has no room for, as the TCP link does.
            let _ = self.tcp_tx.push_back(f.clone());
        }
        self.tx.push_back(f).map_err(|_| LinkBusy)
    }
    fn try_send_trusted(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        if self.is_write_busy() {
            return Err(LinkBusy);
        }
        let f = Frame::from_slice(frame).map_err(|_| LinkBusy)?;
        self.tx.push_back(f).map_err(|_| LinkBusy)
    }
    fn try_recv(&mut self) -> Option<Frame> {
        self.rx.pop_front()
    }
    fn try_recv_with_trust(&mut self) -> Option<(Frame, LinkTrust)> {
        self.rx.pop_front().map(|f| (f, self.trust))
    }
    fn take_event(&mut self) -> Option<LinkEvent> {
        self.events.pop_front()
    }
    fn sync_finished(&mut self) {
        self.sync_finished += 1;
    }
}

/// A console backed by buffers: `input` is what the user typed, `output` what the role wrote
/// (dropped when full, as a real console does).
#[derive(Debug)]
pub struct BufConsole<const N: usize> {
    /// Bytes waiting to be read.
    pub input: Deque<u8, N>,
    /// Bytes written so far.
    pub output: Vec<u8, N>,
}

impl<const N: usize> Default for BufConsole<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> BufConsole<N> {
    /// An empty console.
    pub const fn new() -> Self {
        Self {
            input: Deque::new(),
            output: Vec::new(),
        }
    }

    /// Queues typed bytes; returns how many fit.
    pub fn push_input(&mut self, data: &[u8]) -> usize {
        data.iter()
            .take_while(|&&b| self.input.push_back(b).is_ok())
            .count()
    }

    /// The output as text (`""` if it is not UTF-8).
    pub fn output_str(&self) -> &str {
        core::str::from_utf8(&self.output).unwrap_or("")
    }
}

impl<const N: usize> Console for BufConsole<N> {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let mut n = 0;
        for slot in buf.iter_mut() {
            match self.input.pop_front() {
                Some(b) => {
                    *slot = b;
                    n += 1;
                }
                None => break,
            }
        }
        n
    }
    fn write(&mut self, data: &[u8]) {
        let room = N - self.output.len();
        // Cannot fail: at most `room` bytes are appended.
        let _ = self.output.extend_from_slice(&data[..data.len().min(room)]);
    }
}

impl FakeGps {
    /// A receiver whose guard holds a GPS time it set on an unset clock, not vouched for yet
    /// (firmware built on 1,790,000,000, the time 1,795,000,000).
    pub fn unvouched() -> Self {
        use crate::gps::guard::GpsGuard;
        let t = 1_795_000_000u32;
        let mut g = GpsGuard::new(1_790_000_000, 1000);
        for i in 0..5u32 {
            g.check_fix(47.5, 19.05, 8, 12, t - 4 + i, i * 1000);
        }
        assert!(g.accept_time(t, 0, 4_000), "an unset clock takes it");
        assert!(!g.is_time_vouched());
        let f = Self::default();
        f.available.set(true);
        *f.guard.borrow_mut() = Some(g);
        f
    }
}

/// A GPS receiver whose answers are set by the test, and which records what it was told.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FakeGps {
    /// `available`.
    pub available: core::cell::Cell<bool>,
    /// `enabled`.
    pub enabled: core::cell::Cell<bool>,
    /// The duty interval.
    pub interval: core::cell::Cell<u32>,
    /// The standby threshold.
    pub standby_max: core::cell::Cell<u32>,
    /// The validated fix waiting for a role.
    pub fix: core::cell::Cell<Option<crate::gps::GpsFix>>,
    /// The device switch waiting for a role.
    pub toggle: core::cell::Cell<Option<bool>>,
    /// `time_synced`.
    pub synced: core::cell::Cell<bool>,
    /// What `info` and `state` report.
    pub info: core::cell::Cell<Option<crate::cli::GpsInfo>>,
    /// What `state` reports.
    pub state: core::cell::Cell<crate::gps::GpsState>,
    /// `request_fresh_fix` calls.
    pub fresh: core::cell::Cell<u32>,
    /// `start_once` calls.
    pub once: core::cell::Cell<u32>,
    /// The first-fix window last set, seconds.
    pub first_fix: core::cell::Cell<u32>,
    /// What `fix_stats` reports.
    pub stats: core::cell::Cell<crate::cli::GpsFixStats>,
    /// The GPS guard, when the test gives the receiver one.
    pub guard: core::cell::RefCell<Option<crate::gps::guard::GpsGuard>>,
}

impl crate::gps::GpsLink for FakeGps {
    fn available(&self) -> bool {
        self.available.get()
    }
    fn enabled(&self) -> bool {
        self.enabled.get()
    }
    fn set_enabled(&self, on: bool) {
        self.enabled.set(on);
    }
    fn state(&self) -> crate::gps::GpsState {
        self.state.get()
    }
    fn info(&self, _now_ms: u32) -> crate::cli::GpsInfo {
        self.info.get().unwrap_or(crate::cli::GpsInfo {
            state: crate::cli::GpsState::Standby,
            satellites: 0,
            last_fix_age_s: 0,
            next_search_s: 0,
            acquiring_s: 0,
            fix_live: false,
            position_ndeg: None,
        })
    }
    fn request_fresh_fix(&self) {
        self.fresh.set(self.fresh.get() + 1);
    }
    fn start_once(&self) -> bool {
        self.once.set(self.once.get() + 1);
        true
    }
    fn set_first_fix_timeout_s(&self, sec: u32) {
        self.first_fix.set(sec);
    }
    fn fix_stats(&self) -> crate::cli::GpsFixStats {
        self.stats.get()
    }
    fn poll_interval_s(&self) -> u32 {
        self.interval.get()
    }
    fn set_poll_interval_s(&self, sec: u32) {
        self.interval.set(sec);
    }
    fn set_standby_max_s(&self, sec: u32) {
        self.standby_max.set(sec);
    }
    fn configure(&self, interval_s: u32, standby_max_s: u32, _server: bool, enabled: bool) {
        self.interval.set(interval_s);
        self.standby_max.set(standby_max_s);
        self.enabled.set(enabled);
    }
    fn format_diag(&self, out: &mut dyn core::fmt::Write, _now_ms: u32) {
        let _ = out.write_str("en:1 sat:0 fix:0");
    }
    fn time_synced(&self, _now_ms: u32) -> bool {
        self.synced.get()
    }
    fn take_fix(&self) -> Option<crate::gps::GpsFix> {
        self.fix.take()
    }
    fn take_ui_toggle(&self) -> Option<bool> {
        self.toggle.take()
    }
    fn with_guard(&self, f: &mut dyn FnMut(&mut crate::gps::guard::GpsGuard)) -> bool {
        match self.guard.borrow_mut().as_mut() {
            Some(g) => {
                f(g);
                true
            }
            None => false,
        }
    }
    fn guard_judge_time(
        &self,
        approved: Option<crate::gps::guard::TimeJudgement>,
        gps_time: u32,
        clock: u32,
        now_ms: u32,
        build_epoch: u32,
    ) -> Option<crate::gps::guard::TimeJudgement> {
        match self.guard.borrow_mut().as_mut() {
            Some(g) => {
                g.set_build_epoch(build_epoch);
                Some(g.judge_queued_time(approved, gps_time, clock, now_ms))
            }
            None => approved,
        }
    }
    fn note_gps_time(
        &self,
        j: Option<crate::gps::guard::TimeJudgement>,
        taken: bool,
        corroborated: bool,
        now_ms: u32,
    ) -> bool {
        let mut guard = self.guard.borrow_mut();
        let vouched = guard.as_mut().is_none_or(|g| {
            if let Some(j) = j {
                g.record_time(j, now_ms);
            }
            if corroborated {
                g.vouch_time();
            }
            g.is_time_vouched()
        });
        self.synced.set(taken && vouched);
        vouched
    }
    fn time_vouched(&self) -> bool {
        self.guard
            .borrow()
            .as_ref()
            .is_none_or(crate::gps::guard::GpsGuard::is_time_vouched)
    }
}

/// A board with settable readings.
#[derive(Debug, Clone, PartialEq)]
pub struct FakeBoard {
    /// Manufacturer string.
    pub manufacturer: &'static str,
    /// Battery reading.
    pub battery_mv: Option<u16>,
    /// Number of `battery_mv` calls.
    pub battery_reads: u32,
    /// MCU temperature reading.
    pub temperature_c: Option<f32>,
    /// Number of `mcu_temperature_c` calls.
    pub temp_reads: u32,
    /// External power reading.
    pub external_powered: Option<bool>,
    /// A USB host is on the bus.
    pub usb_host: bool,
    /// `update_running`.
    pub updating: bool,
    /// `gdfu_bootloader`.
    pub gdfu: crate::bootloader::GdfuBootloader,
    /// The last `set_leds_off` call.
    pub leds_off: Option<bool>,
    /// Reset reason text.
    pub reset_reason: &'static str,
    /// Boot voltage.
    pub boot_voltage_mv: u16,
    /// Shutdown reason text.
    pub shutdown_reason: &'static str,
    /// The GPS receiver, if the board has one.
    pub gps: Option<FakeGps>,
    /// A position (lat, lon, alt) `query_sensors` adds on channel 1 for a mask with
    /// `TELEM_PERM_LOCATION`; `None` adds nothing.
    pub location: Option<(f32, f32, f32)>,
    /// Environment sensor readings `query_sensors` adds after the GPS record for a mask with
    /// `TELEM_PERM_ENVIRONMENT`; `None` adds nothing.
    pub env: Option<crate::environment::EnvSnapshot>,
    /// The clock (ms since boot) the environment readings are judged against.
    pub env_now_ms: u64,
    /// Temperature records `query_sensors` adds after the others, on channels 2 and up (a
    /// board with more sensors than a reply holds).
    pub extra_temperatures: u8,
    /// The companion WiFi station's IPv4 address, when it has a lease.
    pub wifi_ip: Option<[u8; 4]>,
    /// The `get pm` reply of a light-sleep board; `None`: no light sleep.
    pub pm_text: Option<&'static str>,
    /// The awake window a light-sleep board has left, seconds.
    pub pm_window_s: u32,
    /// The last `powersaving` setting the CLI applied.
    pub pm_set: Option<bool>,
    /// The UF2 bootloader version token the board reports.
    pub bootloader: Option<&'static str>,
    /// What stands for the tested generator; `None`: the platform has none.
    pub tested_rng: Option<XorShiftRng>,
}

impl Default for FakeBoard {
    fn default() -> Self {
        Self {
            manufacturer: "Seeed Xiao nRF52840",
            battery_mv: Some(4000),
            battery_reads: 0,
            temperature_c: Some(25.0),
            temp_reads: 0,
            external_powered: Some(false),
            usb_host: false,
            updating: false,
            gdfu: crate::bootloader::GdfuBootloader::None,
            leds_off: None,
            reset_reason: "power-on",
            boot_voltage_mv: 4000,
            shutdown_reason: "None",
            gps: None,
            location: None,
            env: None,
            env_now_ms: 0,
            extra_temperatures: 0,
            wifi_ip: None,
            pm_text: None,
            pm_window_s: 0,
            pm_set: None,
            bootloader: None,
            tested_rng: None,
        }
    }
}

impl Board for FakeBoard {
    fn tested_rng(&mut self) -> Option<&mut dyn Rng> {
        self.tested_rng.as_mut().map(|r| r as &mut dyn Rng)
    }
    fn manufacturer(&self) -> &str {
        self.manufacturer
    }
    fn battery_mv(&mut self) -> Option<u16> {
        self.battery_reads += 1;
        self.battery_mv
    }
    fn mcu_temperature_c(&mut self) -> Option<f32> {
        self.temp_reads += 1;
        self.temperature_c
    }
    fn external_powered(&mut self) -> Option<bool> {
        self.external_powered
    }
    fn usb_host_present(&mut self) -> bool {
        self.usb_host
    }
    fn update_running(&mut self) -> bool {
        self.updating
    }
    fn gdfu_bootloader(&mut self) -> crate::bootloader::GdfuBootloader {
        self.gdfu
    }
    fn set_leds_off(&mut self, off: bool) {
        self.leds_off = Some(off);
    }
    fn reset_reason(&self) -> &str {
        self.reset_reason
    }
    fn boot_voltage_mv(&self) -> u16 {
        self.boot_voltage_mv
    }
    fn shutdown_reason(&self) -> &str {
        self.shutdown_reason
    }
    fn pm_stats(&mut self, out: &mut dyn core::fmt::Write) -> bool {
        self.pm_text.is_some_and(|t| out.write_str(t).is_ok())
    }
    fn pm_set_powersaving(&mut self, on: bool) {
        self.pm_set = Some(on);
    }
    fn pm_window_remaining_s(&self) -> u32 {
        self.pm_window_s
    }
    fn bootloader_version(&self) -> Option<&str> {
        self.bootloader
    }
    fn gps(&self) -> Option<&dyn crate::gps::GpsLink> {
        self.gps.as_ref().map(|g| g as &dyn crate::gps::GpsLink)
    }
    fn query_sensors(&mut self, perm_mask: u8, out: &mut crate::board::TelemetryLpp) -> bool {
        let mut any = false;
        if let Some((lat, lon, alt)) = self.location
            && perm_mask & crate::gps::TELEM_PERM_LOCATION != 0
        {
            any |= out.add_gps(1, lat, lon, alt).is_ok();
        }
        if let Some(env) = &self.env {
            any |= crate::environment::append_environment(env, perm_mask, self.env_now_ms, out);
        }
        for i in 0..self.extra_temperatures {
            any |= out.add_temperature(2 + i, 20.0).is_ok();
        }
        any
    }
    fn wifi_connected(&self) -> bool {
        self.wifi_ip.is_some()
    }
    fn wifi_ip(&self, out: &mut dyn core::fmt::Write) -> bool {
        match self.wifi_ip {
            Some([a, b, c, d]) => write!(out, "{a}.{b}.{c}.{d}").is_ok(),
            None => false,
        }
    }
}

/// A radio control that records what it was told.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordingRadioCtl {
    /// The last modem config set.
    pub modem_cfg: Option<ModemConfig>,
    /// The last TX power set.
    pub tx_dbm: Option<i8>,
    /// Number of `set_modem` calls.
    pub modem_sets: u32,
    /// Number of `set_tx_power` calls.
    pub power_sets: u32,
    /// Whether the fake radio supports boosted gain.
    pub supports_boost: bool,
    /// The last boosted-gain request.
    pub boosted: bool,
    /// The last transmit gate published ([`TxGate::Unconfigured`] until a role publishes one).
    pub gate: TxGate,
    /// What the radio runs when it did not take the settings set (`Some(None)`: off the air).
    pub off_settings: Option<Option<(ModemConfig, i8)>>,
    /// The CAD prefs of every `apply_cad` call, oldest first.
    pub cad_applied: Vec<CadPrefs, 8>,
    /// What `apply_cad` reports back as `(offset, base)`; `None` echoes the prefs.
    pub cad_apply_result: Option<(i8, u8)>,
    /// What `cad_offset_base` reports (the staircase moves it).
    pub cad_ob: Option<(i8, u8)>,
    /// Number of `cad_relax_on_tx_starvation` calls.
    pub cad_relaxes: u32,
    /// Number of `cad_reset_stats` calls.
    pub cad_resets: u32,
    /// What `format_lbt_counters` writes.
    pub lbt_text: &'static str,
    /// Number of `reset_lbt_counters` calls.
    pub lbt_resets: u32,
    /// Every `cad_visit` call, oldest first.
    pub cad_visits: Vec<CadVisit, 8>,
    /// The last RX duty-cycle request (`None` until one is made).
    pub dc_wanted: Option<bool>,
    /// What `rx_duty_cycle_active` reports.
    pub dc_active: bool,
    /// What `rx_duty_cycle_fallback` reports.
    pub dc_fallback: bool,
    /// What `dc_restarts` reports.
    pub dc_restarts: u32,
    /// What `restarts` reports.
    pub restarts: Option<(u32, &'static str)>,
    /// What `image_cal_supported` reports.
    pub image_cal: bool,
    /// Every `request_recalibrate` call as `(from_c, to_c)`, oldest first.
    pub recal_requests: Vec<(i16, i16), 4>,
    /// Whether the fake radio can capture damaged frames; `set_damaged_capture` reports it and
    /// only then takes the flag.
    pub supports_damaged: bool,
    /// The damaged-capture flag, as last set on a radio that supports it.
    pub damaged_capture: bool,
    /// Injected damaged frames waiting for `take_damaged`, oldest first. See
    /// [`RecordingRadioCtl::push_damaged`].
    pub damaged: Deque<(RawFrame, RxMeta), 2>,
    /// The bench `dmg-test` state `(percent, corrupted)` of a radio built with it; `None`
    /// (the default) is a radio without the feature.
    pub dmg_test: Option<(u8, u32)>,
    /// `reset_agc` calls.
    pub agc_resets: u32,
    /// The FEM gains the fake board can switch (`HW_FEM_*` bits); 0 is no FEM.
    pub fem_caps: u8,
    /// The FEM gains that are on.
    pub fem_values: u8,
    /// Every `set_fem_gain` the board applied, `(bit, on)`, oldest first.
    pub fem_sets: Vec<(u8, bool), 8>,
}

impl RecordingRadioCtl {
    /// Queues a damaged frame for `take_damaged`. Returns false if the frame is longer than
    /// [`MAX_TRANS_UNIT`] or the queue is full.
    pub fn push_damaged(&mut self, frame: &[u8], snr_q4: i8, rssi_dbm: i16) -> bool {
        let Ok(raw) = RawFrame::from_slice(frame) else {
            return false;
        };
        let meta = RxMeta {
            len: frame.len() as u8, // At most MAX_TRANS_UNIT (255).
            snr_q4,
            rssi_dbm,
        };
        self.damaged.push_back((raw, meta)).is_ok()
    }
}

impl RadioCtl for RecordingRadioCtl {
    fn set_modem(&mut self, cfg: ModemConfig) {
        self.modem_cfg = Some(cfg);
        self.modem_sets += 1;
    }
    fn set_tx_power(&mut self, dbm: i8) {
        self.tx_dbm = Some(dbm);
        self.power_sets += 1;
    }
    /// `Some` once a modem config was set; the power is 0 until one is set.
    fn modem(&self) -> Option<(ModemConfig, i8)> {
        self.modem_cfg.map(|c| (c, self.tx_dbm.unwrap_or(0)))
    }
    fn active(&self) -> (Option<(ModemConfig, i8)>, TxGate) {
        match self.off_settings {
            None => (self.modem(), self.gate),
            Some(run) if self.gate.is_open() => (run, TxGate::NotApplied),
            Some(run) => (run, self.gate),
        }
    }
    fn set_rx_boosted_gain(&mut self, on: bool) -> bool {
        if self.supports_boost {
            self.boosted = on;
        }
        self.supports_boost
    }
    fn rx_boosted_gain_supported(&self) -> bool {
        self.supports_boost
    }
    fn reset_agc(&mut self) {
        self.agc_resets += 1;
    }
    /// The RX gain bit of [`fem_state`](RadioCtl::fem_state), as the app's adapter.
    fn set_fem_rx_gain(&mut self, on: bool) -> bool {
        let bit = meshcore::kiss::HW_FEM_RX_GAIN;
        self.set_fem_gain(bit, on);
        self.fem_caps & bit != 0
    }
    fn fem_state(&mut self) -> (u8, u8) {
        (self.fem_caps, self.fem_values & self.fem_caps)
    }
    fn set_fem_gain(&mut self, bit: u8, on: bool) {
        if self.fem_caps & bit != 0 {
            let _ = self.fem_sets.push((bit, on));
            if on {
                self.fem_values |= bit;
            } else {
                self.fem_values &= !bit;
            }
        }
    }
    fn set_tx_gate(&mut self, gate: TxGate) {
        self.gate = gate;
    }
    fn tx_gate(&self) -> TxGate {
        self.gate
    }
    fn apply_cad(&mut self, c: CadPrefs) -> (i8, u8) {
        let _ = self.cad_applied.push(c);
        self.cad_apply_result.unwrap_or((c.offset, c.stored_base))
    }
    fn cad_offset_base(&self) -> Option<(i8, u8)> {
        self.cad_ob
    }
    fn cad_relax_on_tx_starvation(&mut self) -> bool {
        self.cad_relaxes += 1;
        // A relax moves the offset one step, as the staircase does.
        if let Some((o, base)) = self.cad_ob {
            self.cad_ob = Some((o.saturating_add(1), base));
        }
        true
    }
    fn cad_reset_stats(&mut self) {
        self.cad_resets += 1;
    }
    fn format_lbt_counters(&mut self, out: &mut dyn core::fmt::Write) {
        let _ = out.write_str(self.lbt_text);
    }
    fn reset_lbt_counters(&mut self) {
        self.lbt_resets += 1;
    }
    fn cad_visit(&mut self, v: CadVisit) {
        let _ = self.cad_visits.push(v);
    }
    fn set_rx_duty_cycle(&mut self, on: bool) {
        self.dc_wanted = Some(on);
    }
    fn rx_duty_cycle_active(&self) -> bool {
        self.dc_active
    }
    fn rx_duty_cycle_fallback(&self) -> bool {
        self.dc_fallback
    }
    fn image_cal_supported(&self) -> bool {
        self.image_cal
    }
    fn request_recalibrate(&mut self, from_c: i16, to_c: i16) {
        let _ = self.recal_requests.push((from_c, to_c));
    }
    fn recal_count(&self) -> u32 {
        self.recal_requests.len() as u32
    }
    fn set_damaged_capture(&mut self, on: bool) -> bool {
        if self.supports_damaged {
            self.damaged_capture = on;
        }
        self.supports_damaged
    }
    fn take_damaged(&mut self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        // Drains whatever was injected, whatever the capture flag says, so a test need not
        // order its calls.
        let (frame, meta) = self.damaged.pop_front()?;
        buf[..frame.len()].copy_from_slice(&frame);
        Some(meta)
    }
    fn dmg_test(&mut self, pct: Option<u8>) -> Option<(u8, u32)> {
        let t = self.dmg_test.as_mut()?;
        if let Some(p) = pct {
            t.0 = p;
        }
        Some(*t)
    }
    fn restarts(&self) -> (u32, &'static str) {
        self.restarts.unwrap_or((0, "none"))
    }
    fn dc_restarts(&self) -> u32 {
        self.dc_restarts
    }
}

/// One raw frame.
pub type RawFrame = Vec<u8, MAX_TRANS_UNIT>;

/// A [`Radio`] fed from a queue. Every TX takes a fixed 50 ms of airtime; its outcome is
/// reported by the next `take_send_outcome`.
#[derive(Debug)]
pub struct QueueRadio<const N: usize> {
    /// Frames to receive, with their metadata.
    pub rx: Deque<(RawFrame, RxMeta), N>,
    /// Frames transmitted, oldest first; the oldest is dropped when full.
    pub tx_log: Deque<RawFrame, N>,
    /// The next this-many TX starts are refused by listen-before-talk
    /// ([`TxOutcome::LbtRefused`]); decremented per refusal.
    pub lbt_refuse: u32,
    /// Refuse every TX start with [`TxStartError::Blocked`], as a closed transmit gate does.
    pub blocked: bool,
    /// TX starts refused while `blocked`.
    pub blocked_count: u32,
    /// Frames sent without listen-before-talk; `lbt_refuse` does not hold those back.
    pub no_lbt_sends: u32,
    /// What `lbt_slot_ms` reports (0 = unknown).
    pub lbt_slot_ms: u32,
    /// What `last_rx_end_ms` reports (0 = none).
    pub rx_end_ms: u32,
    /// A reception is in progress the whole time (`is_receiving`): someone keeps the channel busy.
    pub receiving: bool,
    /// Airtime of every frame in ms ([`Self::AIRTIME_MS`] unless a test sets it).
    pub airtime_ms: u32,
    /// Keeps the started frame on the air: its outcome comes once this is false again.
    pub hold_outcome: bool,
    outcome: Option<TxOutcome>,
}

impl<const N: usize> Default for QueueRadio<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> QueueRadio<N> {
    /// Airtime of every frame of a new radio in ms.
    pub const AIRTIME_MS: u32 = 50;

    /// An idle radio with empty queues.
    pub const fn new() -> Self {
        Self {
            rx: Deque::new(),
            tx_log: Deque::new(),
            lbt_refuse: 0,
            blocked: false,
            blocked_count: 0,
            no_lbt_sends: 0,
            lbt_slot_ms: 0,
            rx_end_ms: 0,
            receiving: false,
            airtime_ms: Self::AIRTIME_MS,
            hold_outcome: false,
            outcome: None,
        }
    }

    /// Queues a frame to be received; false if the queue is full or the frame too long.
    pub fn push_rx(&mut self, frame: &[u8], snr_q4: i8, rssi_dbm: i16) -> bool {
        let Ok(raw) = RawFrame::from_slice(frame) else {
            return false;
        };
        let meta = RxMeta {
            len: frame.len() as u8, // At most MAX_TRANS_UNIT (255).
            snr_q4,
            rssi_dbm,
        };
        self.rx.push_back((raw, meta)).is_ok()
    }
}

impl<const N: usize> QueueRadio<N> {
    fn start(&mut self, frame: &[u8], lbt: bool) -> Result<(), TxStartError> {
        if self.blocked {
            self.blocked_count += 1;
            return Err(TxStartError::Blocked);
        }
        if self.outcome.is_some() {
            return Err(TxStartError::Busy);
        }
        let raw = RawFrame::from_slice(frame).map_err(|_| TxStartError::TooLong)?;
        if lbt && self.lbt_refuse > 0 {
            self.lbt_refuse -= 1;
            self.outcome = Some(TxOutcome::LbtRefused);
            return Ok(());
        }
        if !lbt {
            self.no_lbt_sends += 1;
        }
        if self.tx_log.is_full() {
            self.tx_log.pop_front();
        }
        // Cannot fail: a slot was freed above.
        let _ = self.tx_log.push_back(raw);
        self.outcome = Some(TxOutcome::Sent {
            airtime_ms: self.airtime_ms,
        });
        Ok(())
    }
}

impl<const N: usize> Radio for QueueRadio<N> {
    fn recv_raw(&mut self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        let (raw, meta) = self.rx.pop_front()?;
        buf[..raw.len()].copy_from_slice(&raw);
        Some(meta)
    }
    fn est_airtime_ms(&self, _len: usize) -> u32 {
        self.airtime_ms
    }
    fn packet_score(&self, _snr: f32, _len: usize) -> f32 {
        1.0
    }
    fn start_send_raw(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        self.start(frame, true)
    }
    fn start_send_raw_no_lbt(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        self.start(frame, false)
    }
    fn lbt_slot_ms(&self) -> u32 {
        self.lbt_slot_ms
    }
    fn last_rx_end_ms(&self) -> u32 {
        self.rx_end_ms
    }
    fn take_send_outcome(&mut self) -> Option<TxOutcome> {
        if self.hold_outcome {
            return None;
        }
        self.outcome.take()
    }
    fn is_tx_active(&self) -> bool {
        self.outcome.is_some()
    }
    fn on_send_finished(&mut self) {}
    fn is_in_recv_mode(&self) -> bool {
        self.outcome.is_none()
    }
    fn is_receiving(&mut self) -> bool {
        self.receiving
    }
}

/// Every double a [`Sys`] needs, in one place: build a `Sys` with [`Rig::sys`].
#[derive(Debug, Default)]
pub struct Rig {
    /// Monotonic clock.
    pub clock: ManualClock,
    /// Wall clock.
    pub rtc: ManualRtc,
    /// Random source.
    pub rng: XorShiftRng,
    /// Companion link.
    pub link: QueueLink<8>,
    /// Console.
    pub console: BufConsole<1024>,
    /// Board.
    pub board: FakeBoard,
    /// Radio control.
    pub radio: RecordingRadioCtl,
}

impl Default for XorShiftRng {
    fn default() -> Self {
        Self(0x2545_F491_4F6C_DD1D)
    }
}

impl Rig {
    /// A rig at 0 ms with a disconnected link.
    pub fn new() -> Self {
        Self::default()
    }

    /// A [`Sys`] over the rig's doubles. The clock is a `Cell`, so tests can still move it
    /// through `rig.clock` while the `Sys` lives only by re-borrowing; build a new `Sys` per
    /// step as production does.
    pub fn sys(&mut self) -> Sys<'_> {
        Sys {
            env: Env {
                ms: &self.clock,
                rtc: &mut self.rtc,
                rng: &mut self.rng,
            },
            link: &mut self.link,
            console: &mut self.console,
            board: &mut self.board,
            radio: &mut self.radio,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_clock_wraps() {
        let c = ManualClock::new();
        c.set(u32::MAX);
        c.advance(2);
        assert_eq!(c.millis(), 1);
    }

    #[test]
    fn rng_is_deterministic_and_nonzero_seed_safe() {
        let (mut a, mut b) = (XorShiftRng(7), XorShiftRng(7));
        let (mut x, mut y) = ([0u8; 13], [0u8; 13]);
        a.fill_bytes(&mut x);
        b.fill_bytes(&mut y);
        assert_eq!(x, y);
        assert_ne!(x, [0; 13]);
        let mut z = XorShiftRng(0);
        let mut w = [0u8; 8];
        z.fill_bytes(&mut w);
        assert_ne!(w, [0; 8]);
    }

    #[test]
    fn queue_link_backpressure() {
        let mut l = QueueLink::<2>::new();
        assert_eq!(l.try_send(&[1]), Err(LinkBusy)); // disconnected
        l.connect();
        assert_eq!(l.take_event(), Some(LinkEvent::Connected));
        assert_eq!(l.try_send(&[1]), Ok(()));
        assert_eq!(l.try_send(&[2]), Ok(()));
        assert!(l.is_write_busy());
        assert_eq!(l.try_send(&[3]), Err(LinkBusy));
        assert_eq!(l.pop_tx().as_deref(), Some(&[1u8][..]));
        assert!(l.push_rx(&[9, 9]));
        assert_eq!(l.try_recv().as_deref(), Some(&[9u8, 9][..]));
        assert!(!l.push_rx(&[0; 177]));
        l.disconnect();
        assert_eq!(l.take_event(), Some(LinkEvent::Disconnected));
    }

    #[test]
    fn buf_console_roundtrip_and_overflow() {
        let mut c = BufConsole::<4>::new();
        assert_eq!(c.push_input(b"abcdef"), 4);
        let mut b = [0u8; 3];
        assert_eq!(c.read(&mut b), 3);
        assert_eq!(&b, b"abc");
        assert_eq!(c.read(&mut b), 1);
        assert_eq!(c.read(&mut b), 0);
        c.write(b"hello");
        assert_eq!(c.output_str(), "hell");
    }

    #[test]
    fn queue_radio_rx_tx_and_lbt() {
        let mut r = QueueRadio::<2>::new();
        assert!(r.push_rx(&[1, 2, 3], -8, -90));
        let mut buf = [0u8; MAX_TRANS_UNIT];
        let m = r.recv_raw(&mut buf).expect("queued frame");
        assert_eq!((m.len, m.snr_q4, m.rssi_dbm), (3, -8, -90));
        assert_eq!(&buf[..3], &[1, 2, 3]);
        assert!(r.recv_raw(&mut buf).is_none());

        r.lbt_refuse = 1;
        assert_eq!(r.start_send_raw(&[7]), Ok(()));
        assert!(r.is_tx_active());
        assert_eq!(r.start_send_raw(&[8]), Err(TxStartError::Busy));
        assert_eq!(r.take_send_outcome(), Some(TxOutcome::LbtRefused));
        assert!(r.tx_log.is_empty());

        assert_eq!(r.start_send_raw(&[9]), Ok(()));
        assert_eq!(
            r.take_send_outcome(),
            Some(TxOutcome::Sent { airtime_ms: 50 })
        );
        assert_eq!(r.take_send_outcome(), None);
        assert_eq!(r.tx_log.len(), 1);
        assert_eq!(r.est_airtime_ms(10), 50);
    }

    #[test]
    fn recording_radio_ctl_damaged_frames() {
        let mut c = RecordingRadioCtl::default();
        // A radio without capture refuses the flag and keeps nothing.
        assert!(!c.set_damaged_capture(true));
        assert!(!c.damaged_capture);
        c.supports_damaged = true;
        assert!(c.set_damaged_capture(true));
        assert!(c.damaged_capture);
        assert!(c.set_damaged_capture(false));
        assert!(!c.damaged_capture);

        let mut buf = [0u8; MAX_TRANS_UNIT];
        assert_eq!(c.take_damaged(&mut buf), None, "empty queue");
        assert!(c.push_damaged(&[1, 2, 3], -4, -100));
        assert!(c.push_damaged(&[9], 0, -60));
        let m = c.take_damaged(&mut buf).expect("oldest first");
        assert_eq!((m.len, m.snr_q4, m.rssi_dbm), (3, -4, -100));
        assert_eq!(&buf[..3], &[1, 2, 3]);
        let m = c.take_damaged(&mut buf).expect("second frame");
        assert_eq!((m.len, m.snr_q4, m.rssi_dbm), (1, 0, -60));
        assert_eq!(buf[0], 9);
        assert_eq!(c.take_damaged(&mut buf), None);

        // Too long for a frame, and a full queue, are refused.
        assert!(!c.push_damaged(&[0u8; MAX_TRANS_UNIT + 1], 0, 0));
        assert!(
            c.push_damaged(&[0u8; MAX_TRANS_UNIT], 0, 0),
            "a full-size frame fits"
        );
        assert!(c.push_damaged(&[7], 0, 0));
        assert!(!c.push_damaged(&[7], 0, 0), "queue of 2 is full");
    }

    #[test]
    fn recording_radio_ctl() {
        let mut c = RecordingRadioCtl::default();
        assert_eq!(c.modem(), None);
        assert!(!c.set_rx_boosted_gain(true));
        let cfg = ModemConfig {
            freq_mhz: 869.525,
            bw_khz: 250.0,
            sf: 11,
            cr: 5,
        };
        c.set_modem(cfg);
        c.set_tx_power(14);
        assert_eq!(c.modem(), Some((cfg, 14)));
        assert_eq!((c.modem_sets, c.power_sets), (1, 1));
    }
}

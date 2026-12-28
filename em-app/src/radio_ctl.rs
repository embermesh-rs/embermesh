//! `RadioCtlAdapter`: `embermesh::radio_ctl::RadioCtl` over `em_radio::RadioControl`.

use em_radio::cad::CadConfig;
use em_radio::lr2021::{FREQ_RANGE_HF_HZ, HF_POWER_DBM};
use em_radio::timing::preamble_len_for_sf;
use em_radio::{LoraChipKind, LoraHwCaps, RadioControl};
use embermesh::effects::ModemConfig;
use embermesh::prefs::lora_bw_hz;
use embermesh::radio_ctl::{CadPrefs, CadVisit, RadioCtl};
use embermesh::tx_guard::TxGate;
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::kiss::HW_FEM_RX_GAIN;
use meshcore::radio::RxMeta;

/// The LoRa sync word of the MeshCore private network (`cfg.public_network = false`).
pub const SYNC_WORD: u8 = 0x12;

/// Lowest TX power the adapter asks for, dBm (ZephCore clamps at -9; SX1261 goes lower but
/// MeshCore never asks).
const MIN_POWER_DBM: i8 = -9;

/// Converts the roles' radio requests to the driver's units: `freq_hz = round(MHz * 1e6)`; the
/// bandwidth is the LoRa bandwidth its whole-kHz part names, as ZephCore's `bw_khz_to_enum`
/// (`7.8` is the chip's 7 812 Hz, `62.5` is 62 500 Hz; see [`lora_bw_hz`]), else
/// `round(kHz * 1e3)`, which the chip then refuses; power clamped to the board's maximum, sync
/// word 0x12, preamble from the spreading factor.
#[derive(Debug)]
pub struct RadioCtlAdapter {
    ctl: RadioControl,
    hw: LoraHwCaps,
    cur: Option<(ModemConfig, i8)>,
    /// The last power asked for (kept apart from `cur` so a power set before any modem still
    /// applies to the first `set_modem`, even if the radio has not yet applied it).
    power: Option<i8>,
    /// The transmit gate the role last published (closed until it publishes one).
    gate: TxGate,
}

impl RadioCtlAdapter {
    /// An adapter over `ctl` for a board with `hw`.
    pub fn new(ctl: RadioControl, hw: LoraHwCaps) -> Self {
        Self {
            ctl,
            hw,
            cur: None,
            power: None,
            gate: TxGate::Unconfigured,
        }
    }

    /// `dbm` limited to what this board's chip and front end allow.
    fn clamp_power(&self, dbm: i8) -> i8 {
        let lo = if self.hw.chip == LoraChipKind::Sx1261 {
            -17
        } else {
            MIN_POWER_DBM
        };
        // A board maximum below the floor still wins: never exceed the front end's limit.
        dbm.max(lo).min(self.hw.max_power_dbm)
    }

    /// `dbm` (already within the board's limits) limited to what the chip takes at `freq_hz`:
    /// an LR2021's 2.4 GHz amplifier gives less, and its driver refuses a whole preset that asks
    /// for more.
    fn band_power(&self, dbm: i8, freq_hz: u32) -> i8 {
        if self.hw.chip == LoraChipKind::Lr2021 && FREQ_RANGE_HF_HZ.contains(&freq_hz) {
            dbm.min(HF_POWER_DBM.1)
        } else {
            dbm
        }
    }

    /// The driver's parameters for `cfg` at `dbm`.
    fn driver_config(cfg: &ModemConfig, dbm: i8) -> em_radio::ModemConfig {
        em_radio::ModemConfig {
            freq_hz: to_hz(cfg.freq_mhz, 1e6),
            bw_hz: lora_bw_hz(cfg.bw_khz).unwrap_or_else(|| to_hz(cfg.bw_khz, 1e3)),
            sf: cfg.sf,
            cr: cfg.cr,
            tx_power_dbm: dbm,
            sync_word: SYNC_WORD,
            preamble_len: preamble_len_for_sf(cfg.sf),
        }
    }

    /// The power in force: the last one asked for, else the one the radio runs now.
    fn power(&self) -> i8 {
        self.power
            .or_else(|| self.ctl.modem_config().map(|m| m.tx_power_dbm))
            .unwrap_or(self.hw.max_power_dbm)
    }
}

/// `value * scale` rounded to the nearest integer, saturating at the `u32` range (and 0 for NaN
/// or negative input, which the chip then rejects as out of range).
fn to_hz(value: f32, scale: f64) -> u32 {
    let v = f64::from(value) * scale;
    if v > 0.0 {
        // Round half up (core has no `round`); `as` saturates for floats.
        (v + 0.5) as u32
    } else {
        0
    }
}

impl RadioCtl for RadioCtlAdapter {
    fn set_modem(&mut self, cfg: ModemConfig) {
        // The power asked for is kept: a later sub-GHz preset gets it back.
        let power = self.clamp_power(self.power());
        let dbm = self.band_power(power, to_hz(cfg.freq_mhz, 1e6));
        self.ctl.set_modem_config(Self::driver_config(&cfg, dbm));
        self.power = Some(power);
        self.cur = Some((cfg, dbm));
    }

    /// Sets the power; before any modem was set it is only remembered, for the first
    /// `set_modem`: the radio has no parameters anyone asked for yet.
    fn set_tx_power(&mut self, dbm: i8) {
        let dbm = self.clamp_power(dbm);
        self.power = Some(dbm);
        if let Some((cfg, _)) = self.cur {
            let dbm = self.band_power(dbm, to_hz(cfg.freq_mhz, 1e6));
            self.cur = Some((cfg, dbm));
            self.ctl.set_modem_config(Self::driver_config(&cfg, dbm));
        }
    }

    fn modem(&self) -> Option<(ModemConfig, i8)> {
        self.cur
    }

    fn active(&self) -> (Option<(ModemConfig, i8)>, TxGate) {
        if self.ctl.in_force() {
            return (self.cur, self.gate);
        }
        let running = self.ctl.running_config().map(|m| {
            let cfg = ModemConfig {
                freq_mhz: (f64::from(m.freq_hz) / 1e6) as f32,
                bw_khz: m.bw_hz as f32 / 1e3,
                sf: m.sf,
                cr: m.cr,
            };
            (cfg, m.tx_power_dbm)
        });
        let gate = if self.gate.is_open() {
            TxGate::NotApplied
        } else {
            self.gate
        };
        (running, gate)
    }

    /// Opens or closes the radio's transmit gate; logs each change.
    fn set_tx_gate(&mut self, gate: TxGate) {
        if gate != self.gate {
            match gate {
                TxGate::Open => ::log::info!("tx gate: open"),
                g => ::log::warn!("tx gate: closed ({}), transmit disabled", g.label()),
            }
            self.gate = gate;
        }
        // Idempotent, so a role that never publishes after a gate change cannot leave the
        // radio out of step.
        self.ctl.set_tx_open(gate.is_open());
    }

    fn tx_gate(&self) -> TxGate {
        self.gate
    }

    fn tx_blocked(&self) -> u32 {
        self.ctl.tx_blocked()
    }

    fn rx_diag(&self) -> (u32, u32) {
        self.ctl.rx_diag()
    }

    fn restarts(&self) -> (u32, &'static str) {
        let (n, why) = self.ctl.restarts();
        (n, why.label())
    }

    /// Both chip drivers support boosted gain.
    fn set_rx_boosted_gain(&mut self, on: bool) -> bool {
        self.ctl.set_rx_boosted_gain(on);
        true
    }

    fn rx_boosted_gain_supported(&self) -> bool {
        true
    }

    /// Only where the chip's board wires the FEM's receive-path select (the Heltec T096).
    fn set_fem_rx_gain(&mut self, on: bool) -> bool {
        self.ctl.set_fem_rx_gain(on)
    }

    /// RX gain only, and only on such a board (ZephCore exposes no FEM TX gain anywhere).
    fn fem_state(&mut self) -> (u8, u8) {
        match self.ctl.fem_rx_gain() {
            Some(on) => (HW_FEM_RX_GAIN, if on { HW_FEM_RX_GAIN } else { 0 }),
            None => (0, 0),
        }
    }

    fn set_fem_gain(&mut self, bit: u8, on: bool) {
        if bit == HW_FEM_RX_GAIN {
            self.ctl.set_fem_rx_gain(on);
        }
    }

    /// The radio service runs it on a chip that needs AGC resets (the SX126x), else ignores it.
    fn reset_agc(&mut self) {
        self.ctl.reset_agc();
    }

    /// The radio service's latest instantaneous RSSI sample (taken for the noise floor).
    fn current_rssi(&mut self) -> Option<i16> {
        self.ctl.last_rssi_inst()
    }

    /// ZephCore `formatCadStatus`, produced by the radio service's CAD state.
    fn format_cad_status(&mut self, out: &mut dyn core::fmt::Write, cap: usize) -> bool {
        self.ctl.format_cad_status(out, cap)
    }

    /// ZephCore `formatLbtCounters`; a radio without a base peak has no channel check (or is not
    /// configured yet).
    fn format_lbt_counters(&mut self, out: &mut dyn core::fmt::Write) {
        let symbols = self.ctl.lbt_cad_symbols();
        // The CLI's writer cuts the text and never fails.
        let _ = em_radio::format_lbt_counters(
            &self.ctl.lbt_counters(),
            symbols != 0,
            self.ctl.lbt_slot_ms(),
            symbols,
            out,
        );
    }

    fn reset_lbt_counters(&mut self) {
        self.ctl.reset_lbt_counters();
    }

    fn apply_cad(&mut self, c: CadPrefs) -> (i8, u8) {
        self.ctl.set_cad_config(CadConfig {
            auto: c.auto,
            offset: c.offset,
            probe_interval_s: c.probe_interval_s,
            busycap_pct: c.busycap_pct,
            stored_base: c.stored_base,
        })
    }

    /// `None` until the radio has a base peak (it is not configured yet).
    fn cad_offset_base(&self) -> Option<(i8, u8)> {
        let (off, base) = self.ctl.cad_offset_base();
        (base != 0).then_some((off, base))
    }

    fn cad_relax_on_tx_starvation(&mut self) -> bool {
        self.ctl.cad_relax_on_tx_starvation()
    }

    fn cad_reset_stats(&mut self) {
        self.ctl.cad_reset_stats();
    }

    fn cad_visit(&mut self, v: CadVisit) {
        match v {
            CadVisit::Begin { new_preset } => self.ctl.cad_begin_visit(new_preset),
            CadVisit::End => self.ctl.cad_end_visit(),
        }
    }

    fn set_rx_duty_cycle(&mut self, on: bool) {
        self.ctl.set_rx_duty_cycle(on);
    }

    fn rx_duty_cycle_active(&self) -> bool {
        self.ctl.rx_duty_cycle_active()
    }

    fn rx_duty_cycle_fallback(&self) -> bool {
        self.ctl.rx_duty_cycle_fallback() != em_radio::DcFallback::None
    }

    fn dc_restarts(&self) -> u32 {
        self.ctl.dc_restarts()
    }

    fn image_cal_supported(&self) -> bool {
        self.ctl.image_cal_supported()
    }

    fn last_tx_start_ms(&self) -> Option<u32> {
        self.ctl.last_tx_start_ms()
    }

    /// Logs the drift (ZephCore's line) and asks the radio service to recalibrate.
    fn request_recalibrate(&mut self, from_c: i16, to_c: i16) {
        ::log::info!(
            "imagecal: chip temp moved {} C ({} -> {}) - recalibrating",
            (i32::from(to_c) - i32::from(from_c)).abs(),
            from_c,
            to_c
        );
        self.ctl.recalibrate();
    }

    fn recal_count(&self) -> u32 {
        self.ctl.recal_count()
    }

    /// Forwards to the radio service; `false` while no slot is attached (any role but the
    /// companion). One log line per call (the role calls it only on a toggle, and at boot when
    /// on); never a frame.
    fn set_damaged_capture(&mut self, on: bool) -> bool {
        let ok = self.ctl.set_damaged_capture(on);
        ::log::info!("dmg: capture {}", if on && ok { "on" } else { "off" });
        ok
    }

    fn take_damaged(&mut self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        self.ctl.take_damaged(buf)
    }

    fn dmg_test(&mut self, pct: Option<u8>) -> Option<(u8, u32)> {
        self.ctl.dmg_test(pct)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::port_radio::testchip::{FakeErr, Rig, hw, rig};
    use embermesh::prefs::{RadioKind, radio_bw_valid, radio_freq_valid};

    fn mc(freq_mhz: f32, bw_khz: f32, sf: u8, cr: u8) -> ModemConfig {
        ModemConfig {
            freq_mhz,
            bw_khz,
            sf,
            cr,
        }
    }

    #[test]
    fn unit_conversion() {
        assert_eq!(to_hz(869.5, 1e6), 869_500_000);
        assert_eq!(to_hz(62.5, 1e3), 62_500);
        assert_eq!(to_hz(7.8, 1e3), 7_800);
        assert_eq!(to_hz(915.0, 1e6), 915_000_000);
        // f32 cannot hold 869.618 exactly; the nearest Hz of what it holds.
        assert_eq!(to_hz(869.618, 1e6), 869_617_981);
        assert_eq!(to_hz(-1.0, 1e6), 0);
        assert_eq!(to_hz(f32::NAN, 1e6), 0);
        assert_eq!(to_hz(1e30, 1e6), u32::MAX);
    }

    #[test]
    fn driver_config_fields() {
        let c = RadioCtlAdapter::driver_config(&mc(869.5, 62.5, 8, 5), 14);
        assert_eq!(
            c,
            em_radio::ModemConfig {
                freq_hz: 869_500_000,
                bw_hz: 62_500,
                sf: 8,
                cr: 5,
                tx_power_dbm: 14,
                sync_word: 0x12,
                preamble_len: 32,
            }
        );
        assert_eq!(
            RadioCtlAdapter::driver_config(&mc(869.5, 125.0, 11, 8), 0).preamble_len,
            16
        );
    }

    /// The narrow bandwidths as typed on the CLI or in the app reach the chip as its own
    /// values (the entries of the drivers' bandwidth tables), as ZephCore's `bw_khz_to_enum`.
    #[test]
    fn typed_bandwidths_map_to_the_chip_values() {
        for (khz, hz) in [
            (7.8, 7_812),
            (7.81, 7_812),
            (10.4, 10_417),
            (15.6, 15_625),
            (20.8, 20_833),
            (31.25, 31_250),
            (41.7, 41_667),
            (62.5, 62_500),
            (125.0, 125_000),
            (250.0, 250_000),
            (500.0, 500_000),
        ] {
            let c = RadioCtlAdapter::driver_config(&mc(869.5, khz, 8, 5), 14);
            assert_eq!(c.bw_hz, hz, "{khz} kHz");
        }
        // The wide LR2021 bandwidths under both names.
        for (khz, hz) in [(200.0, 203_000), (203.0, 203_000), (812.0, 812_000)] {
            let c = RadioCtlAdapter::driver_config(&mc(2400.0, khz, 8, 5), 10);
            assert_eq!(c.bw_hz, hz, "{khz} kHz");
        }
        // A value that names no bandwidth is passed on exactly, for the chip to refuse.
        let c = RadioCtlAdapter::driver_config(&mc(869.5, 100.0, 8, 5), 14);
        assert_eq!(c.bw_hz, 100_000);
    }

    /// The bandwidths the prefs accept on an LR1110 build are exactly the ones its driver has: a
    /// preset the driver refuses would leave the previous one running with transmit open.
    #[test]
    fn lr1110_prefs_bandwidths_are_the_drivers() {
        for khz in 0..=1000u16 {
            let khz = f32::from(khz);
            let driver = lora_bw_hz(khz).is_some_and(|hz| {
                em_radio::lr1110::BANDWIDTHS
                    .iter()
                    .any(|&(have, _)| have == hz)
            });
            let prefs = radio_bw_valid(khz, 500.0, RadioKind::Lr1110);
            assert_eq!(prefs, driver, "{khz} kHz");
        }
    }

    /// The frequencies the prefs accept for each radio are exactly the ones its driver tunes to.
    #[test]
    fn prefs_frequencies_are_the_drivers() {
        use em_radio::{lr1110, lr2021, sx126x};
        for (radio, driver) in [
            (RadioKind::Sx126x, &[sx126x::FREQ_RANGE_HZ][..]),
            (RadioKind::Lr1110, &[lr1110::FREQ_RANGE_HZ][..]),
            (
                RadioKind::Lr2021,
                &[lr2021::FREQ_RANGE_LF_HZ, lr2021::FREQ_RANGE_HF_HZ][..],
            ),
        ] {
            let taken = |mhz: f32| driver.iter().any(|r| r.contains(&to_hz(mhz, 1e6)));
            let same = |mhz: f32| {
                assert_eq!(radio_freq_valid(mhz, radio), taken(mhz), "{radio:?} {mhz}");
            };
            assert_eq!(radio.freq_ranges().len(), driver.len(), "{radio:?}");
            // Both sides of every end, to the neighbouring values an f32 holds.
            for range in driver {
                for hz in [*range.start(), *range.end()] {
                    let end = (f64::from(hz) / 1e6) as f32;
                    [end.next_down(), end, end.next_up()]
                        .into_iter()
                        .for_each(same);
                }
            }
            (100..=2600u16).map(f32::from).for_each(same);
        }
    }

    #[test]
    fn an_lr2021_power_is_limited_on_2_4_ghz_only() {
        let Rig { service, port, .. } = rig();
        let mut lr = hw();
        lr.chip = LoraChipKind::Lr2021;
        let mut a = RadioCtlAdapter::new(port.control(), lr);
        a.set_tx_power(22);
        crate::port_radio::testchip::drive(service, async {
            a.set_modem(mc(2400.0, 812.0, 7, 5));
            assert_eq!(a.modem().unwrap().1, 12);
            a.set_tx_power(20);
            assert_eq!(a.modem().unwrap().1, 12);
            a.set_tx_power(-9);
            assert_eq!(a.modem().unwrap().1, -9);
            a.set_tx_power(20);
            // Back below 1 GHz the power asked for is in force again.
            a.set_modem(mc(869.5, 62.5, 7, 5));
            assert_eq!(a.modem().unwrap().1, 20);
        });
    }

    #[test]
    fn clamping() {
        let Rig { port, .. } = rig();
        let mut a = RadioCtlAdapter::new(port.control(), hw()); // max 22
        assert_eq!(a.clamp_power(30), 22);
        assert_eq!(a.clamp_power(22), 22);
        assert_eq!(a.clamp_power(-9), -9);
        assert_eq!(a.clamp_power(-30), -9);
        a.hw.max_power_dbm = 10;
        assert_eq!(a.clamp_power(22), 10);
        a.hw.chip = LoraChipKind::Sx1261;
        assert_eq!(a.clamp_power(-30), -17);
    }

    #[test]
    fn set_modem_and_power_reach_the_chip() {
        let Rig {
            fake,
            service,
            port,
            ..
        } = rig();
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        assert_eq!(a.modem(), None);
        crate::port_radio::testchip::drive(service, async {
            // No power asked for: the rig's default, 22 dBm.
            a.set_modem(mc(869.5, 62.5, 9, 6));
            fake.until("modem", |s| s.configs.len() == 1).await;
            assert_eq!(
                fake.st().configs[0],
                em_radio::ModemConfig {
                    freq_hz: 869_500_000,
                    bw_hz: 62_500,
                    sf: 9,
                    cr: 6,
                    tx_power_dbm: 22,
                    sync_word: 0x12,
                    preamble_len: 16,
                }
            );
            assert_eq!(a.modem(), Some((mc(869.5, 62.5, 9, 6), 22)));

            // Power changes re-send the modem at the new power, clamped.
            a.set_tx_power(100);
            fake.until("power", |s| s.configs.len() == 2).await;
            assert_eq!(fake.st().configs[1].tx_power_dbm, 22);
            a.set_tx_power(10);
            fake.until("power", |s| s.configs.len() == 3).await;
            assert_eq!(fake.st().configs[2].tx_power_dbm, 10);
            assert_eq!(a.modem().unwrap().1, 10);

            // A later set_modem keeps the power.
            a.set_modem(mc(915.0, 250.0, 7, 5));
            fake.until("modem2", |s| s.configs.len() == 4).await;
            assert_eq!(fake.st().configs[3].tx_power_dbm, 10);
            assert_eq!(fake.st().configs[3].freq_hz, 915_000_000);
            assert_eq!(fake.st().configs[3].preamble_len, 32);
        });
    }

    #[test]
    fn power_before_any_modem_waits_for_the_first_modem() {
        let Rig {
            fake,
            service,
            port,
            ..
        } = rig();
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        crate::port_radio::testchip::drive(service, async {
            a.set_tx_power(5);
            for _ in 0..50 {
                embassy_futures::yield_now().await;
            }
            // Nobody asked for the parameters the port was built with.
            assert!(fake.st().configs.is_empty());
            assert_eq!(a.modem(), None);
            a.set_modem(mc(869.5, 62.5, 8, 5));
            fake.until("modem", |s| s.configs.len() == 1).await;
            assert_eq!(fake.st().configs[0].tx_power_dbm, 5);
        });
    }

    /// `active` tells what the chip runs, `modem` what was asked for.
    #[test]
    fn active_is_what_the_chip_runs() {
        let Rig {
            fake,
            service,
            port,
            ..
        } = rig();
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        let old = (mc(869.5, 62.5, 9, 6), 22);
        let new = (mc(907.0, 250.0, 10, 5), 22);
        // Before the service runs, nothing is on the air; a closed gate keeps its own reason.
        a.set_modem(old.0);
        assert_eq!(a.active(), (None, TxGate::Unconfigured));
        a.set_tx_gate(TxGate::Open);
        assert_eq!(a.active(), (None, TxGate::NotApplied));
        crate::port_radio::testchip::drive(service, async {
            fake.until("modem", |s| s.configs.len() == 1).await;
            assert_eq!(a.active(), (Some(old), TxGate::Open));

            // A chip fault: off the air.
            fake.st().fault = Some(FakeErr::Fault);
            a.set_modem(new.0);
            // Not taken up yet: still on the old settings, and no longer allowed to send.
            assert_eq!(a.active(), (Some(old), TxGate::NotApplied));
            fake.until("tried", |s| s.configs.len() == 2).await;
            assert_eq!(a.active(), (None, TxGate::NotApplied));
            assert_eq!(a.modem(), Some(new));
            assert_eq!(a.tx_gate(), TxGate::Open);

            // Refused parameters: receiving on the old settings.
            fake.st().fault = None;
            a.set_modem(old.0);
            fake.until("back", |s| s.configs.len() == 3).await;
            fake.st().fault = Some(FakeErr::Refused);
            a.set_modem(new.0);
            fake.until("refused", |s| s.configs.len() == 5).await;
            assert_eq!(a.active(), (Some(old), TxGate::NotApplied));
        });
    }

    #[test]
    fn rx_boost_is_forwarded_and_supported() {
        let Rig {
            fake,
            service,
            port,
            ..
        } = rig();
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        crate::port_radio::testchip::drive(service, async {
            assert!(a.set_rx_boosted_gain(false));
            fake.until("boost", |s| s.boosts == [false]).await;
            assert!(a.set_rx_boosted_gain(true));
            fake.until("boost", |s| s.boosts == [false, true]).await;
        });
    }

    #[test]
    fn fem_rx_gain_is_unsupported_on_a_board_without_the_line() {
        let Rig { fake, port, .. } = rig();
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        assert!(!a.set_fem_rx_gain(false));
        assert_eq!(a.fem_state(), (0, 0));
        a.set_fem_gain(HW_FEM_RX_GAIN, false);
        assert_eq!(a.fem_state(), (0, 0));
        assert!(fake.st().fems.is_empty());
    }

    #[test]
    fn fem_rx_gain_reaches_the_chip_and_reads_back() {
        let Rig {
            fake,
            service,
            port,
            ..
        } = crate::port_radio::testchip::rig_fem();
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        crate::port_radio::testchip::drive(service, async {
            // On at power-on: the LNA in the receive path.
            assert_eq!(a.fem_state(), (HW_FEM_RX_GAIN, HW_FEM_RX_GAIN));
            assert!(a.set_fem_rx_gain(false));
            assert_eq!(a.fem_state(), (HW_FEM_RX_GAIN, 0));
            fake.until("fem off", |s| s.fems == [false]).await;
            // The KISS path: only the RX gain bit acts.
            a.set_fem_gain(1 << 1, true);
            a.set_fem_gain(HW_FEM_RX_GAIN, true);
            assert_eq!(a.fem_state(), (HW_FEM_RX_GAIN, HW_FEM_RX_GAIN));
            fake.until("fem on", |s| s.fems == [false, true]).await;
        });
    }

    #[test]
    fn tx_gate_closes_and_opens_the_port_and_counts_refusals() {
        use meshcore::radio::{Radio, TxStartError};
        let Rig { port, .. } = rig();
        let mut port = port;
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        // The rig opens its port; an adapter starts closed and says so once a gate is published.
        assert_eq!(a.tx_gate(), TxGate::Unconfigured);
        a.set_tx_gate(TxGate::Unconfigured);
        assert_eq!(port.start_send_raw(&[1]), Err(TxStartError::Blocked));
        a.set_tx_gate(TxGate::PendingReboot);
        assert_eq!(a.tx_gate(), TxGate::PendingReboot);
        assert_eq!(port.start_send_raw(&[1]), Err(TxStartError::Blocked));
        assert_eq!(a.tx_blocked(), 2);
        a.set_tx_gate(TxGate::Open);
        assert_eq!(a.tx_gate(), TxGate::Open);
        // Open, but the rig's radio service never ran: not ready, which is not "blocked".
        assert_eq!(port.start_send_raw(&[1]), Err(TxStartError::NotReady));
        assert_eq!(a.tx_blocked(), 2);
    }

    #[test]
    fn current_rssi_is_none_before_the_first_sample() {
        let Rig { port, .. } = rig();
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        assert_eq!(a.current_rssi(), None);
    }

    #[test]
    fn cad_status_is_zephcores_formatter() {
        let Rig { port, .. } = rig();
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        let mut s = std::string::String::new();
        // Base 0 (radio not configured yet).
        assert!(a.format_cad_status(&mut s, 160));
        assert_eq!(s, "cad n/a");
        let mut direct = std::string::String::new();
        assert!(port.control().format_cad_status(&mut direct, 160));
        assert_eq!(s, direct);
        // Cut at the capacity, like snprintf.
        let mut s = std::string::String::new();
        assert!(a.format_cad_status(&mut s, 4));
        assert_eq!(s, "cad");
    }

    #[test]
    fn lbt_counters_follow_the_radio_and_clear() {
        use meshcore::radio::{Radio, TxStartError};
        let Rig {
            fake,
            service,
            mut port,
        } = rig();
        port.control()
            .set_modem_config(crate::port_radio::testchip::initial());
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        let text = |a: &mut RadioCtlAdapter| {
            let mut s = std::string::String::new();
            a.format_lbt_counters(&mut s);
            s
        };
        assert!(text(&mut a).starts_with(" lbt:none gate:0 slot:"));
        crate::port_radio::testchip::drive(service, async {
            fake.until("configured", |s| !s.configs.is_empty()).await;
            for _ in 0..50 {
                embassy_futures::yield_now().await;
            }
            assert_eq!(port.start_send_raw(&[1]), Ok(()));
            assert_eq!(port.start_send_raw(&[2]), Err(TxStartError::Busy));
            fake.until("the transmit", |s| s.txs == 1).await;
            assert_eq!(
                text(&mut a),
                " clr:1 busy:0(0%) rx:0 err:0 gate:1 slot:20ms cad:4s"
            );
            a.reset_lbt_counters();
            assert_eq!(
                text(&mut a),
                " clr:0 busy:0(0%) rx:0 err:0 gate:0 slot:20ms cad:4s"
            );
        });
    }

    #[test]
    fn cad_calls_map_one_to_one() {
        let Rig { port, .. } = rig();
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        // Unconfigured: no base yet, so no offset to observe.
        assert_eq!(a.cad_offset_base(), None);
        let c = CadPrefs {
            auto: true,
            offset: 2,
            probe_interval_s: 15,
            busycap_pct: 15,
            stored_base: 0,
        };
        assert_eq!(
            a.apply_cad(c),
            port.control().set_cad_config(CadConfig {
                auto: true,
                offset: 2,
                probe_interval_s: 15,
                busycap_pct: 15,
                stored_base: 0,
            })
        );
        a.cad_visit(CadVisit::Begin { new_preset: true });
        a.cad_visit(CadVisit::End);
        a.cad_reset_stats();
        // Nothing to relax at an unconfigured base.
        let _ = a.cad_relax_on_tx_starvation();
    }

    #[test]
    fn damaged_capture_needs_an_attached_slot() {
        static SLOT: em_radio::DamagedSlot = em_radio::DamagedSlot::new();
        let Rig { port, .. } = rig();
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        let mut buf = [0u8; MAX_TRANS_UNIT];
        // No slot: refused, and nothing to take.
        assert!(!a.set_damaged_capture(true));
        assert_eq!(a.take_damaged(&mut buf), None);
        port.control().attach_damaged(&SLOT);
        assert!(a.set_damaged_capture(true));
        assert!(a.set_damaged_capture(false));
        assert_eq!(a.take_damaged(&mut buf), None, "the slot is empty");
        assert_eq!(a.ctl.damaged_stats(), (0, 0));
    }

    #[test]
    fn duty_cycle_request_reaches_the_shared_state() {
        let Rig { port, .. } = rig();
        let mut a = RadioCtlAdapter::new(port.control(), hw());
        assert!(!a.rx_duty_cycle_active());
        a.set_rx_duty_cycle(true);
        // Wanted, not active: the service enters duty cycle at its next RX entry.
        assert!(!a.rx_duty_cycle_active());
        assert_eq!(a.dc_restarts(), 0);
    }
}

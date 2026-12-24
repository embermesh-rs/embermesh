//! Radio control as the roles see it.
//!
//! embermesh stays free of the radio driver crate: the application adapts its radio control to
//! this trait, and the host simulation implements it on the simulated radio.

use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::radio::RxMeta;

use crate::effects::ModemConfig;
use crate::prefs::NodePrefs;
use crate::tx_guard::TxGate;

/// The CAD prefs as the radio takes them (`setCadParams`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CadPrefs {
    /// Adaptive optimiser on (`cad.auto`).
    pub auto: bool,
    /// The persisted offset (`cad.offset`).
    pub offset: i8,
    /// Probe interval in seconds; 0 = probing off (`probe.interval`).
    pub probe_interval_s: u8,
    /// Airtime cap in percent (`cad.busycap`).
    pub busycap_pct: u8,
    /// The base peak the offset was learned against; 0 = unknown (`cad_base`).
    pub stored_base: u8,
}

impl From<&NodePrefs> for CadPrefs {
    fn from(p: &NodePrefs) -> Self {
        Self {
            auto: p.cad_auto != 0,
            offset: p.cad_offset,
            probe_interval_s: p.probe_interval,
            busycap_pct: p.cad_busycap,
            stored_base: p.cad_base,
        }
    }
}

/// A `tempradio` visit, as the adaptive CAD sees it (`setRadioOverride`, `clearRadioOverride`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CadVisit {
    /// A temporary preset is up.
    Begin {
        /// It differs from the running preset, so CAD starts at that preset's base; false holds
        /// the running preset's offset.
        new_preset: bool,
    },
    /// The temporary preset ended.
    End,
}

/// Non-blocking radio settings. A change is applied by the implementation after a frame the
/// radio chip already has, never in the middle of one; later frames go out on the new settings.
pub trait RadioCtl {
    /// Sets the modem parameters.
    fn set_modem(&mut self, cfg: ModemConfig);
    /// Sets the TX power in dBm.
    fn set_tx_power(&mut self, dbm: i8);
    /// The parameters last set, if any: what the radio runs or is working towards.
    fn modem(&self) -> Option<(ModemConfig, i8)>;
    /// What the radio really runs, for `get radio.active`: its parameters (`None` while it is off
    /// the air) and the gate, which is [`TxGate::NotApplied`] while an open gate is overruled
    /// because those are not the parameters last set. The default is a radio that takes every
    /// setting at once.
    fn active(&self) -> (Option<(ModemConfig, i8)>, TxGate) {
        (self.modem(), self.tx_gate())
    }
    /// Turns RX boosted gain on or off; returns whether the radio supports it.
    fn set_rx_boosted_gain(&mut self, _on: bool) -> bool {
        false
    }
    /// Whether [`set_rx_boosted_gain`](Self::set_rx_boosted_gain) is supported, without
    /// changing anything (the KISS `GetCapabilities` bit).
    fn rx_boosted_gain_supported(&self) -> bool {
        false
    }
    /// Routes receive through the external FEM's LNA (`true`) or around it through its bypass
    /// path (`false`), applied live; returns whether the board can (ZephCore's
    /// `setFemRxEnable`, only where the FEM's receive-path select is wired). Transmit is
    /// unaffected. Default: a board without one, `false`.
    fn set_fem_rx_gain(&mut self, _on: bool) -> bool {
        false
    }
    /// Asks the radio for one AGC reset (the KISS modem's periodic reset, MeshCore 1.19
    /// `resetAGC`); the radio runs it when it can, after any frame. Default: nothing.
    fn reset_agc(&mut self) {}
    /// The external front-end module's gains as `(capabilities, values)`, both masks of
    /// `meshcore::kiss::HW_FEM_*` bits: which gains the board can switch, and which are on.
    /// `(0, 0)` (the default) is a board without a controllable FEM.
    fn fem_state(&mut self) -> (u8, u8) {
        (0, 0)
    }
    /// Switches the FEM gain `bit` (one `HW_FEM_*` bit) on or off; nothing for a bit the board
    /// cannot switch. The caller reads the result back with [`fem_state`](Self::fem_state).
    fn set_fem_gain(&mut self, _bit: u8, _on: bool) {}
    /// Writes the CAD status text (at most `cap` bytes) for the CLI; returns whether the radio
    /// has one.
    fn format_cad_status(&mut self, _out: &mut dyn core::fmt::Write, _cap: usize) -> bool {
        false
    }
    /// Writes the radio's listen-before-talk counters for `get lbt.stats`, starting with a space
    /// (` clr:120 busy:30(20%) ..`): they follow the dispatcher's part. The default writes
    /// nothing, a radio that counts none (`Radio::formatLbtCounters`).
    fn format_lbt_counters(&mut self, _out: &mut dyn core::fmt::Write) {}
    /// Zeroes those counters (`clear stats`).
    fn reset_lbt_counters(&mut self) {}
    /// Last instantaneous RSSI sample (dBm), at most a few seconds old; `None` if none yet.
    fn current_rssi(&mut self) -> Option<i16> {
        None
    }
    /// Publishes the transmit gate (see [`crate::tx_guard`]): while it is not
    /// [`TxGate::Open`] the radio refuses and counts every frame it is asked to send. Receive is
    /// unaffected. The default ignores it (a control without a gate never blocks).
    fn set_tx_gate(&mut self, _gate: TxGate) {}
    /// The gate in force. The default is open.
    fn tx_gate(&self) -> TxGate {
        TxGate::Open
    }
    /// Frames refused because the gate was closed, since boot.
    fn tx_blocked(&self) -> u32 {
        0
    }
    /// Chip diagnostics `(packet-status retries, frames with RSSI raw 0)`, since boot.
    fn rx_diag(&self) -> (u32, u32) {
        (0, 0)
    }
    /// Times the radio chip was restarted since boot because it did not work, and why it last had
    /// to be (plain text).
    fn restarts(&self) -> (u32, &'static str) {
        (0, "none")
    }
    /// Pushes the CAD prefs to the radio; returns the offset and base peak now in force, which
    /// the caller stores back into its prefs (`applyCadPrefs`). The default echoes the prefs.
    fn apply_cad(&mut self, c: CadPrefs) -> (i8, u8) {
        (c.offset, c.stored_base)
    }
    /// The radio's CAD offset and base peak; `None` when it has no adaptive CAD.
    fn cad_offset_base(&self) -> Option<(i8, u8)> {
        None
    }
    /// Relaxes CAD one step after TX starvation; true if a step was taken.
    fn cad_relax_on_tx_starvation(&mut self) -> bool {
        false
    }
    /// Clears the CAD probe statistics.
    fn cad_reset_stats(&mut self) {}
    /// A `tempradio` visit begins or ends.
    fn cad_visit(&mut self, _v: CadVisit) {}
    /// Wants RX duty cycling on or off, applied at the next RX entry.
    fn set_rx_duty_cycle(&mut self, _on: bool) {}
    /// Whether the chip is actually duty-cycling its RX.
    fn rx_duty_cycle_active(&self) -> bool {
        false
    }
    /// Whether RX duty cycle is wanted but continuous RX is in use (the preamble is too short
    /// or the wake time over budget). EmberMesh-only: ZephCore only logs it.
    fn rx_duty_cycle_fallback(&self) -> bool {
        false
    }
    /// Duty-cycle RX restarts since boot.
    fn dc_restarts(&self) -> u32 {
        0
    }
    /// Whether the radio recalibrates on a board-temperature drift (a chip with that need,
    /// configured). The default says no, and the roles then never read the temperature.
    fn image_cal_supported(&self) -> bool {
        false
    }
    /// Millisecond stamp (wrapping) of the radio's last TX start; `None` before the first.
    fn last_tx_start_ms(&self) -> Option<u32> {
        None
    }
    /// Asks for a recalibration because the board temperature moved from `from_c` to `to_c`
    /// (degrees Celsius; for the log). The radio runs it when it is idle, so it may come later.
    fn request_recalibrate(&mut self, _from_c: i16, _to_c: i16) {}
    /// Recalibrations the radio has run since boot.
    fn recal_count(&self) -> u32 {
        0
    }
    /// Turns capture of damaged frames on or off: frames whose payload CRC failed but whose
    /// header was valid are kept for [`RadioCtl::take_damaged`] instead of being dropped.
    /// Returns whether the radio can capture them (false: no capture, nothing is kept).
    fn set_damaged_capture(&mut self, _on: bool) -> bool {
        false
    }
    /// Takes the oldest captured damaged frame into `buf` and returns its metadata; `None` when
    /// none is waiting. Damaged frames never reach the normal receive path.
    fn take_damaged(&mut self, _buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        None
    }
    /// Bench feature `dmg-test` of the radio: sets the share of clean frames it corrupts
    /// (percent) when `pct` is given, and returns `(percent, frames corrupted so far)`. `None`
    /// when the radio is not built with the feature (the default).
    fn dmg_test(&mut self, _pct: Option<u8>) -> Option<(u8, u32)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A radio that implements only the required methods, so every default applies.
    struct Plain;

    impl RadioCtl for Plain {
        fn set_modem(&mut self, _cfg: ModemConfig) {}
        fn set_tx_power(&mut self, _dbm: i8) {}
        fn modem(&self) -> Option<(ModemConfig, i8)> {
            None
        }
    }

    #[test]
    fn damaged_capture_defaults_refuse_and_take_nothing() {
        let mut r = Plain;
        assert!(!r.set_damaged_capture(true));
        assert!(!r.set_damaged_capture(false));
        let mut buf = [0xAAu8; MAX_TRANS_UNIT];
        assert_eq!(r.take_damaged(&mut buf), None);
        assert_eq!(r.dmg_test(Some(5)), None);
        assert_eq!(buf[0], 0xAA, "the buffer is untouched");
    }
}

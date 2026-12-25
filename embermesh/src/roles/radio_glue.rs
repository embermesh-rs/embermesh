//! What every role does with the radio's adaptive CAD and RX duty cycle.
//!
//! - Boot and `CliHost::apply_cad_prefs`: push the CAD prefs, read the operating offset and base
//!   back (`applyCadPrefs`).
//! - Boot only: the RX duty-cycle policy (A1). `set rxduty` says "reboot to apply".
//! - Every step: [`CadSync`] surfaces offset changes so the role saves them
//!   (`Dispatcher::maintenance` + `onCadOffsetChanged`), and relaxes CAD after TX starvation.

use core::fmt;

use meshcore::dispatcher::LbtStats;

use crate::cli::DcState;
use crate::ext::lbt_backoff::format_lbt_status;
use crate::prefs::NodePrefs;
use crate::radio_ctl::{CadPrefs, RadioCtl};
use crate::role::RoleKind;

/// `applyCadPrefs`: pushes the CAD prefs and stores the radio's offset and base back.
pub(crate) fn apply_cad_prefs(prefs: &mut NodePrefs, radio: &mut dyn RadioCtl) {
    let (offset, base) = radio.apply_cad(CadPrefs::from(&*prefs));
    prefs.cad_offset = offset;
    prefs.cad_base = base;
}

/// Whether `kind` runs duty-cycled RX with these prefs: `rx_dc` honoured only where
/// [`RoleKind::may_duty_cycle`].
pub(crate) fn duty_cycle_wanted(prefs: &NodePrefs, kind: RoleKind) -> bool {
    prefs.rx_duty_cycle != 0 && kind.may_duty_cycle()
}

/// Boot: asks the radio for the RX mode the role's policy allows.
pub(crate) fn apply_duty_cycle(prefs: &NodePrefs, kind: RoleKind, radio: &mut dyn RadioCtl) {
    radio.set_rx_duty_cycle(duty_cycle_wanted(prefs, kind));
}

/// Boot: the FEM's RX gain (ZephCore `apply_radio_prefs`, and the KISS modem's boot:
/// `setFemRxEnable(prefs.fem_rxgain != 0)`), then both of the above. A board without a
/// switchable FEM receive path ignores the first.
pub(crate) fn boot_radio_policy(prefs: &mut NodePrefs, kind: RoleKind, radio: &mut dyn RadioCtl) {
    radio.set_fem_rx_gain(prefs.fem_rxgain != 0);
    apply_cad_prefs(prefs, radio);
    apply_duty_cycle(prefs, kind, radio);
}

/// The text of `get lbt.stats`: the dispatcher's part, then the radio's counters.
pub(crate) fn format_lbt_stats(
    stats: &LbtStats,
    radio: &mut dyn RadioCtl,
    out: &mut dyn fmt::Write,
) -> bool {
    if format_lbt_status(stats, out).is_err() {
        return false;
    }
    radio.format_lbt_counters(out);
    true
}

/// The `dc:` field of `get radio.active`.
pub(crate) fn dc_state(prefs: &NodePrefs, kind: RoleKind, radio: &dyn RadioCtl) -> DcState {
    if radio.rx_duty_cycle_active() {
        DcState::On
    } else if prefs.rx_duty_cycle != 0 && kind.may_duty_cycle() && radio.rx_duty_cycle_fallback() {
        DcState::Fallback
    } else if prefs.rx_duty_cycle != 0 && !kind.may_duty_cycle() {
        DcState::ForcedOff
    } else {
        DcState::Off
    }
}

/// The last CAD `(offset, base)` the role saw. All-zero is its initial state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CadSync {
    seen: bool,
    offset: i8,
    base: u8,
    /// Radio chip restarts last seen.
    restarts: u32,
}

impl CadSync {
    /// A fresh tracker.
    pub(crate) const fn new() -> Self {
        Self {
            seen: false,
            offset: 0,
            base: 0,
            restarts: 0,
        }
    }

    /// Whether the radio chip was restarted since the last call. It was deaf before that, for
    /// longer than the dispatcher can see, so the role sets the flag for a radio not receiving.
    pub(crate) fn radio_restarted(&mut self, radio: &dyn RadioCtl) -> bool {
        let n = radio.restarts().0;
        core::mem::replace(&mut self.restarts, n) != n
    }

    /// One step: relaxes CAD if `relax` (TX starvation was reported), then compares the radio's
    /// `(offset, base)` with the last seen. The first observation is remembered and, when it
    /// differs from `prefs`, written into them (ZephCore's guarded boot write-back); a later
    /// change is written into `prefs` too. Returns true when the prefs need saving.
    pub(crate) fn step(
        &mut self,
        relax: bool,
        prefs: &mut NodePrefs,
        radio: &mut dyn RadioCtl,
    ) -> bool {
        if relax {
            // The result (a step taken, or already at the least sensitive step) needs no action:
            // a step shows up as an offset change below.
            let _ = radio.cad_relax_on_tx_starvation();
        }
        let Some((offset, base)) = radio.cad_offset_base() else {
            return false;
        };
        if !self.seen {
            self.seen = true;
            self.offset = offset;
            self.base = base;
            // The boot read-back (`apply_cad_prefs`) ran before the chip was configured, so it
            // saw base 0 and no re-anchor: the pair now in force may differ from the prefs.
            // ZephCore writes it back and saves at boot when it differs; this is that write.
            if (prefs.cad_offset, prefs.cad_base) == (offset, base) {
                return false;
            }
            prefs.cad_offset = offset;
            prefs.cad_base = base;
            return true;
        }
        if (offset, base) == (self.offset, self.base) {
            return false;
        }
        self.offset = offset;
        self.base = base;
        prefs.cad_offset = offset;
        prefs.cad_base = base;
        true
    }
}

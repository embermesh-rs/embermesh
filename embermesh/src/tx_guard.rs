//! The transmit guard ("no preset = no transmit").
//!
//! A node may transmit only when its radio preset was set on purpose and the radio runs that
//! preset. A freshly flashed node runs the build default (869.618 MHz, EU), which is wrong for
//! most of the world, so it listens but does not transmit until a preset is configured
//! (`set radio`, the companion's SET_RADIO_PARAMS, the KISS SET_RADIO).
//!
//! The roles compute a [`TxGate`] and publish it through
//! [`RadioCtl::set_tx_gate`](crate::radio_ctl::RadioCtl::set_tx_gate); the radio port refuses
//! (and counts) every frame while it is not [`TxGate::Open`]. Receive is never affected.
//!
//! Persistence (server roles and companion): a tiny marker file, `radio_unset`, next to the
//! prefs. It is written when a boot finds no prefs at all and removed when a preset is set, so a
//! prefs file that exists without the marker (a ZephCore volume, or an EmberMesh volume from
//! before the guard) counts as configured and in-place upgrades keep working. `prefs.json`
//! keeps ZephCore's format. A load that finds an invalid saved preset (see
//! [`NodePrefs::fix_radio`](crate::prefs::NodePrefs::fix_radio)) writes the marker too, so the
//! default preset that replaced it is never transmitted on. While no preset is set, every prefs
//! save first makes sure the marker is on flash, and fails if it cannot. A factory reset formats the volume, which clears the state. KISS has
//! RAM-only prefs and runs the build default at every boot, so it is unconfigured until the
//! host sends SET_RADIO again.

use crate::effects::ModemConfig;

/// Why the node may or may not transmit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TxGate {
    /// Transmit allowed.
    Open,
    /// No preset was ever set: transmit is off. This is also the state of a radio before any
    /// role has published a gate.
    #[default]
    Unconfigured,
    /// The saved preset differs from the one the radio runs (a change waiting for a reboot).
    PendingReboot,
    /// The radio has not taken the settings asked for (yet). Reported by
    /// [`RadioCtl::active`](crate::radio_ctl::RadioCtl::active), never published by a role.
    NotApplied,
}

impl TxGate {
    /// Whether frames may be transmitted.
    pub const fn is_open(self) -> bool {
        matches!(self, Self::Open)
    }

    /// The boot console warning for a closed gate.
    pub const BOOT_WARNING: &'static str = "WARNING: radio not configured: transmit disabled until a preset is set (set radio ...)\r\n";

    /// The CLI error for a command that would transmit, `None` while the gate is open.
    pub const fn cli_error(self) -> Option<&'static str> {
        match self {
            // While the radio is still retrying its settings, frames wait in the queue.
            Self::Open | Self::NotApplied => None,
            Self::Unconfigured => Some("Err - radio not configured"),
            Self::PendingReboot => Some("Err - radio change pending, reboot to apply"),
        }
    }

    /// Short text for logs and `get radio.active`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Unconfigured => "not configured",
            Self::PendingReboot => "pending reboot",
            Self::NotApplied => "settings not applied",
        }
    }
}

/// What a boot found out about the saved radio preset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RadioPreset {
    /// Nobody set one, or the saved one was refused.
    #[default]
    Unset,
    /// One was set.
    Set,
    /// One was loaded, but reading the marker failed. Transmit stays off for this boot; the
    /// prefs are saved without a marker, or one read error would close the node for good.
    Unknown,
}

/// A role's transmit-guard state. All-zero is "unconfigured, no marker", so a role's blank stays
/// all-zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TxGuard {
    preset: RadioPreset,
    /// The `radio_unset` marker is on flash.
    marker: bool,
}

impl TxGuard {
    /// Unconfigured, no marker (the blank state).
    pub const fn new() -> Self {
        Self {
            preset: RadioPreset::Unset,
            marker: false,
        }
    }

    /// State after a boot: `preset` as the store resolved it. Unless one is set, the marker is
    /// (or may be) on flash.
    pub fn boot(&mut self, preset: RadioPreset) {
        self.preset = preset;
        self.marker = preset != RadioPreset::Set;
    }

    /// A preset was set explicitly.
    pub fn mark_configured(&mut self) {
        self.preset = RadioPreset::Set;
    }

    /// Whether a preset was set (or an existing config was loaded).
    pub const fn is_configured(&self) -> bool {
        matches!(self.preset, RadioPreset::Set)
    }

    /// Whether the prefs hold a preset nobody chose, so a save must put the marker first.
    pub const fn is_unset(&self) -> bool {
        matches!(self.preset, RadioPreset::Unset)
    }

    /// The marker on flash is stale: configured, yet the file is still there. The persister
    /// removes it after the prefs are written, then calls [`marker_removed`](Self::marker_removed).
    pub const fn marker_stale(&self) -> bool {
        self.is_configured() && self.marker
    }

    /// The marker was removed from flash.
    pub fn marker_removed(&mut self) {
        self.marker = false;
    }

    /// The gate for a node that saved `saved` and whose radio runs `active`.
    ///
    /// `temporary` says a `tempradio` preset is running: a preset asked for on purpose, so the
    /// node may transmit on it, configured or not (it falls back to the saved gate when the
    /// preset reverts).
    pub fn gate(
        &self,
        saved: &ModemConfig,
        active: Option<ModemConfig>,
        temporary: bool,
    ) -> TxGate {
        if temporary {
            TxGate::Open
        } else if !self.is_configured() {
            TxGate::Unconfigured
        } else if active.as_ref() != Some(saved) {
            TxGate::PendingReboot
        } else {
            TxGate::Open
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: ModemConfig = ModemConfig {
        freq_mhz: 869.618,
        bw_khz: 62.5,
        sf: 7,
        cr: 5,
    };
    const B: ModemConfig = ModemConfig {
        freq_mhz: 910.525,
        bw_khz: 62.5,
        sf: 7,
        cr: 5,
    };

    #[test]
    fn blank_is_unconfigured_and_closed() {
        let g = TxGuard::new();
        assert!(!g.is_configured());
        assert_eq!(g.gate(&A, Some(A), false), TxGate::Unconfigured);
        assert_eq!(TxGate::default(), TxGate::Unconfigured);
    }

    #[test]
    fn configured_is_open_only_when_active_equals_saved() {
        let mut g = TxGuard::new();
        g.boot(RadioPreset::Set);
        assert_eq!(g.gate(&A, Some(A), false), TxGate::Open);
        assert_eq!(g.gate(&B, Some(A), false), TxGate::PendingReboot);
        assert_eq!(g.gate(&A, None, false), TxGate::PendingReboot);
        // A running tempradio is a deliberate difference.
        assert_eq!(g.gate(&B, Some(A), true), TxGate::Open);
    }

    #[test]
    fn a_running_tempradio_opens_the_gate_even_unconfigured() {
        let mut g = TxGuard::new();
        g.boot(RadioPreset::Unset);
        assert_eq!(g.gate(&A, Some(B), true), TxGate::Open);
        assert_eq!(g.gate(&A, Some(A), false), TxGate::Unconfigured);
    }

    #[test]
    fn marker_lifecycle() {
        let mut g = TxGuard::new();
        g.boot(RadioPreset::Unset);
        assert!(!g.marker_stale());
        g.mark_configured();
        assert!(g.marker_stale());
        g.marker_removed();
        assert!(!g.marker_stale());
        assert!(g.is_configured());
        g.boot(RadioPreset::Set);
        assert!(!g.marker_stale());
    }

    #[test]
    fn messages() {
        assert_eq!(TxGate::Open.cli_error(), None);
        assert_eq!(
            TxGate::Unconfigured.cli_error(),
            Some("Err - radio not configured")
        );
        assert!(TxGate::PendingReboot.cli_error().is_some());
        assert_eq!(TxGate::NotApplied.label(), "settings not applied");
        assert!(!TxGate::NotApplied.is_open());
        assert!(TxGate::BOOT_WARNING.contains("radio not configured: transmit disabled"));
    }
}

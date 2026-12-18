//! The confirmation sheets of the Settings pages ([`Change`]) and small radio helpers.
//!
//! A change whose setting has a confirm class ([`ConfirmClass`]) goes through a sheet before the
//! UI asks the node; the safe button is the default where a mistake is costly (radio, TX power,
//! Bluetooth, PIN, client repeat, power off, factory reset). A change that the node saved for the
//! next boot then offers "Restart now" ([`Change::Restart`]); "Later" leaves the menu's
//! "Restart to apply" row.

use crate::format::{self, fmt};
use crate::model::{ConfirmClass, NodeStatus, RadioParams, SettingId, SettingValue};
use crate::presets;

/// The warning of a radio change.
pub const RADIO_WARN: &str = "Applies after a restart; the node does not transmit until then. \
                              A wrong setting can cut you off from your mesh.";
/// The radio warning for settings that are no preset.
pub const RADIO_WARN_CUSTOM: &str = "Applies after a restart; the node does not transmit until \
                                     then. These settings may not be legal in your region.";
/// The warning before Bluetooth goes off.
pub const BLE_OFF_WARN: &str = "The phone app stops working until you turn Bluetooth back on \
                                here.";
/// The warning before the PIN changes.
pub const PIN_WARN: &str =
    "Phones already paired keep access. New phones need the new PIN. Restart needed.";
/// The warning before powering off.
pub const POWER_OFF_WARN: &str = "The node stops and the screen goes dark. Press the power key \
                                  to start it again.";
/// The first factory reset warning.
pub const ERASE_WARN: &str = "Erases the node's identity, contacts, messages, channels, \
                              settings and pairings. The SD card store becomes unreadable. Back \
                              up first if you may want any of it.";
/// The client repeat warning.
pub const REPEAT_WARN: &str = "This node will also relay other people's packets. For off-grid use.";

/// A change waiting for confirmation, or the restart question after one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// Set a setting.
    Set {
        /// Which.
        id: SettingId,
        /// The new value.
        value: SettingValue,
        /// Its sheet.
        confirm: ConfirmClass,
    },
    /// Run an action setting (restart, power off, factory reset, set location from GPS).
    Action {
        /// Which.
        id: SettingId,
        /// Its sheet.
        confirm: ConfirmClass,
    },
    /// Restart now? Offered after a change that applies after a restart. `radio`: a radio change
    /// waits, so the node does not transmit until then.
    Restart {
        /// A radio change is waiting.
        radio: bool,
    },
    /// The shade's Bluetooth tile, with a phone connected: turning Bluetooth off drops it.
    BleOff,
    /// The shade's advert tile: a flood advert transmits.
    Advert,
}

impl Change {
    /// Sheet title.
    pub fn title(&self) -> &'static str {
        match self {
            Change::Set { id, value, .. } => match (id, value) {
                (SettingId::Name, _) => "Save name?",
                (SettingId::Radio, _) => "Change radio?",
                (SettingId::TxPower, _) => "Change TX power?",
                (SettingId::Bluetooth, SettingValue::Bool(false)) => "Turn Bluetooth off?",
                (SettingId::Bluetooth, _) => "Turn Bluetooth on?",
                (SettingId::BlePin, _) => "Change PIN?",
                (SettingId::ClientRepeat, SettingValue::Bool(false)) => "Stop relaying?",
                (SettingId::ClientRepeat, _) => "Relay packets?",
                _ => "Save?",
            },
            Change::Action { id, .. } => match id {
                SettingId::Restart => "Restart now?",
                SettingId::PowerOff => "Power off?",
                SettingId::FactoryReset => "Erase everything?",
                SettingId::SetLocationFromGps => "Set fixed location?",
                _ => "Continue?",
            },
            Change::Restart { .. } => "Restart now?",
            Change::BleOff => "Turn Bluetooth off?",
            Change::Advert => "Send flood advert?",
        }
    }

    /// Sheet buttons: the first does it, the second leaves it.
    pub fn buttons(&self) -> [&'static str; 2] {
        match self {
            Change::Set { id, value, .. } => match (id, value) {
                (SettingId::Radio, _) => ["Change radio", "Cancel"],
                (SettingId::Bluetooth | SettingId::ClientRepeat, SettingValue::Bool(false)) => {
                    ["Turn off", "Cancel"]
                }
                (SettingId::Bluetooth | SettingId::ClientRepeat, _) => ["Turn on", "Cancel"],
                (SettingId::BlePin, _) => ["Change PIN", "Cancel"],
                _ => ["Save", "Cancel"],
            },
            Change::Action { id, .. } => match id {
                SettingId::Restart => ["Restart now", "Cancel"],
                SettingId::PowerOff => ["Power off", "Cancel"],
                SettingId::FactoryReset => ["Continue", "Cancel"],
                _ => ["Save", "Cancel"],
            },
            Change::Restart { .. } => ["Restart now", "Later"],
            Change::BleOff => ["Turn off", "Cancel"],
            Change::Advert => ["Send", "Cancel"],
        }
    }

    /// The button highlighted when the sheet opens: Cancel where a mistake is costly.
    pub fn default_sel(&self) -> usize {
        let class = match self {
            Change::Set { confirm, .. } | Change::Action { confirm, .. } => *confirm,
            Change::Restart { .. } => ConfirmClass::Restart,
            Change::BleOff => ConfirmClass::Ble,
            Change::Advert => ConfirmClass::Radio,
        };
        match class {
            ConfirmClass::None | ConfirmClass::Save | ConfirmClass::Restart => 0,
            ConfirmClass::Radio
            | ConfirmClass::Ble
            | ConfirmClass::Pin
            | ConfirmClass::Repeat
            | ConfirmClass::PowerOff
            | ConfirmClass::Erase => 1,
        }
    }

    /// Paragraph under the title.
    pub fn body(&self) -> Option<&'static str> {
        match self {
            Change::Set { id, value, .. } => match (id, value) {
                (SettingId::Radio, SettingValue::Radio(r)) if presets::find(r).is_none() => {
                    Some(RADIO_WARN_CUSTOM)
                }
                (SettingId::Radio, _) => Some(RADIO_WARN),
                (SettingId::TxPower, _) => Some("Applies after a restart."),
                (SettingId::Bluetooth, SettingValue::Bool(false)) => Some(BLE_OFF_WARN),
                (SettingId::Bluetooth, _) => Some("Phones can connect again."),
                (SettingId::BlePin, _) => Some(PIN_WARN),
                (SettingId::ClientRepeat, SettingValue::Bool(false)) => {
                    Some("This node stops relaying other people's packets.")
                }
                (SettingId::ClientRepeat, _) => Some(REPEAT_WARN),
                _ => None,
            },
            Change::Action { id, .. } => match id {
                SettingId::Restart => Some("The node restarts now. It is back in a few seconds."),
                SettingId::PowerOff => Some(POWER_OFF_WARN),
                SettingId::FactoryReset => Some(ERASE_WARN),
                SettingId::SetLocationFromGps => {
                    Some("The fixed location becomes the current GPS position.")
                }
                _ => None,
            },
            Change::Restart { radio: true } => Some(
                "Saved. The new radio settings apply after a restart; until then the node \
                 does not transmit.",
            ),
            Change::Restart { radio: false } => Some("Saved. The change applies after a restart."),
            Change::BleOff => Some("Disconnect the phone and turn Bluetooth off?"),
            Change::Advert => Some("Sends a flood advert now. It costs airtime on the whole mesh."),
        }
    }

    /// Detail lines (label, value). Never the PIN.
    pub fn lines(&self) -> heapless::Vec<(&'static str, heapless::String<40>), 3> {
        let mut v = heapless::Vec::new();
        if let Change::Set { id, value, .. } = self {
            match (id, value) {
                (SettingId::Name, SettingValue::Text(n)) => {
                    let _ = v.push(("Name", fmt!(40, "{n}")));
                }
                (SettingId::Radio, SettingValue::Radio(r)) => {
                    if let Some(n) = presets::label(r) {
                        let _ = v.push(("Preset", fmt!(40, "{n}")));
                    }
                    let _ = v.push(("Radio", radio_line(r)));
                }
                (SettingId::TxPower, SettingValue::Int(d)) => {
                    let _ = v.push(("Power", fmt!(40, "{d} dBm")));
                }
                _ => {}
            }
        }
        v
    }

    /// True for the restart question asked after a change.
    pub fn is_restart(&self) -> bool {
        matches!(self, Change::Restart { .. })
    }
}

/// `910.525 MHz SF7 BW62.5 CR5`.
pub fn radio_line(r: &RadioParams) -> heapless::String<40> {
    fmt!(
        40,
        "{} MHz SF{} BW{} CR{}",
        format::mhz(r.freq_khz),
        r.sf,
        format::bw_khz(r.bw_hz),
        r.cr
    )
}

/// The settings a status reports, as [`RadioParams`].
pub fn params_of(s: &NodeStatus) -> RadioParams {
    RadioParams {
        freq_khz: s.radio.freq_khz,
        bw_hz: s.radio.bw_hz,
        sf: s.radio.sf,
        cr: s.radio.cr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::PRESETS;

    fn set(id: SettingId, value: SettingValue) -> Change {
        Change::Set {
            id,
            value,
            confirm: id.base_desc().confirm,
        }
    }

    #[test]
    fn costly_changes_default_to_cancel() {
        assert_eq!(
            set(SettingId::Radio, SettingValue::Radio(PRESETS[0].radio)).default_sel(),
            1
        );
        assert_eq!(
            set(SettingId::TxPower, SettingValue::Int(3)).default_sel(),
            1
        );
        assert_eq!(
            set(SettingId::Bluetooth, SettingValue::Bool(false)).default_sel(),
            1
        );
        assert_eq!(
            set(SettingId::BlePin, SettingValue::Pin(0)).default_sel(),
            1
        );
        assert_eq!(
            set(SettingId::ClientRepeat, SettingValue::Bool(true)).default_sel(),
            1
        );
        let act = |id: SettingId| Change::Action {
            id,
            confirm: id.base_desc().confirm,
        };
        assert_eq!(act(SettingId::PowerOff).default_sel(), 1);
        assert_eq!(act(SettingId::FactoryReset).default_sel(), 1);
        assert_eq!(act(SettingId::Restart).default_sel(), 0, "Restart now");
        assert_eq!(act(SettingId::SetLocationFromGps).default_sel(), 0, "Save");
        assert_eq!(Change::Restart { radio: true }.default_sel(), 0);
        assert_eq!(
            act(SettingId::FactoryReset).buttons(),
            ["Continue", "Cancel"]
        );
        assert_eq!(act(SettingId::Restart).buttons()[0], "Restart now");
    }

    #[test]
    fn sheets_name_the_change_but_never_the_pin() {
        let l = set(SettingId::Radio, SettingValue::Radio(PRESETS[0].radio)).lines();
        assert_eq!(l[0].1.as_str(), "Australia");
        assert_eq!(l[1].1.as_str(), "915.800 MHz SF10 BW250 CR5");
        let custom = RadioParams {
            freq_khz: 906_000,
            bw_hz: 500_000,
            sf: 11,
            cr: 5,
        };
        let c = set(SettingId::Radio, SettingValue::Radio(custom));
        assert_eq!(c.body(), Some(RADIO_WARN_CUSTOM));
        assert_eq!(c.lines().len(), 1, "no preset line for custom settings");
        let p = set(SettingId::BlePin, SettingValue::Pin(654_321));
        assert!(p.lines().is_empty());
        assert!(!alloc::format!("{p:?}").contains("654321"));
        assert_eq!(
            set(SettingId::Bluetooth, SettingValue::Bool(false)).body(),
            Some(BLE_OFF_WARN)
        );
        assert!(Change::Restart { radio: false }.body().is_some());
    }
}

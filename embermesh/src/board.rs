//! Board information a role reads synchronously.
//!
//! The `Board` is split: this is the sync info part. Reboot, power-off and bootloader
//! entry stay with the platform and are reached only through [`crate::role::Halt`].

use core::fmt;

use meshcore::lpp::CayenneLpp;
use meshcore::rng::Rng;

use crate::bootloader::GdfuBootloader;
use crate::cli::{OtaStart, OtaStop};
use crate::storage::StorageUsage;

/// The telemetry buffer: a CayenneLPP payload that fits one packet with its response header.
pub type TelemetryLpp = CayenneLpp<{ meshcore::consts::MAX_PACKET_PAYLOAD - 4 }>;

/// The PA fan of a board with one (the LilyGo T-Beam 1W), for `get fan`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FanStatus {
    /// The temperature next to the PA in tenths of a degree Celsius; `None` while there is no
    /// plausible reading (the fan then runs, unless its mode is `off`).
    pub temp_dc: Option<i16>,
    /// The fan runs.
    pub on: bool,
    /// Seconds left of the cooldown after a transmission that ran the fan (the whole cooldown
    /// while such a transmission is on the air); 0 when none.
    pub cooldown_s: u16,
}

/// Sync, non-blocking board facts for the CLI and the stats replies.
pub trait Board {
    /// The manufacturer string (`CONFIG_ZEPHCORE_BOARD_MANUFACTURER`).
    fn manufacturer(&self) -> &str;
    /// Battery voltage in mV, if the board can measure it.
    fn battery_mv(&mut self) -> Option<u16>;
    /// MCU die temperature in degrees Celsius, if available.
    fn mcu_temperature_c(&mut self) -> Option<f32>;
    /// Whether external power (VBUS) is present, if the board can tell.
    fn external_powered(&mut self) -> Option<bool>;
    /// Whether a USB host is on the bus, on a board that cannot tell external power (no VBUS line)
    /// but can see that. Only the low-battery mode asks: a host stops it, as external power does.
    fn usb_host_present(&mut self) -> bool {
        false
    }
    /// Whether the node takes an update right now. The low-battery mode does not hibernate then;
    /// the platform bounds the time.
    fn update_running(&mut self) -> bool {
        false
    }
    /// Eco of the low-battery mode: switches every LED off, or back to the stored LED settings.
    fn set_leds_off(&mut self, _off: bool) {}
    /// Why the MCU last reset, as text.
    fn reset_reason(&self) -> &str {
        "?"
    }
    /// Why the previous run powered off, as text (`None`, `Low Voltage`, `User Request`,
    /// `Unknown`): read from the shutdown marker at boot.
    fn shutdown_reason(&self) -> &str {
        "None"
    }
    /// The battery voltage measured at boot, in mV (0 if unknown).
    fn boot_voltage_mv(&self) -> u16 {
        0
    }
    /// Storage usage cached by the platform after its last storage operation, if known.
    fn storage_kb(&self) -> Option<StorageUsage> {
        None
    }
    /// Appends environment/GPS readings allowed by `perm_mask` (`TELEM_PERM_*` bits); false =
    /// none.
    fn query_sensors(&mut self, _perm_mask: u8, _out: &mut TelemetryLpp) -> bool {
        false
    }
    /// Sensor `io` command (upstream `MainBoard::getGpio`).
    fn gpio(&mut self) -> u32 {
        0
    }
    /// Sensor `io` command (upstream `MainBoard::setGpio`).
    fn set_gpio(&mut self, _v: u32) {}
    /// The GPS receiver, on a board that has one. `None` makes every GPS command answer as
    /// ZephCore does without one.
    fn gps(&self) -> Option<&dyn crate::gps::GpsLink> {
        None
    }
    /// `start ota`: the platform starts its over-the-air update path, or says there is none.
    fn ota_start(&mut self) -> OtaStart {
        OtaStart::Unavailable
    }
    /// `start ota` from `app_link` (the phone app's link) or not (the USB console). A platform
    /// that answers the app link differently overrides this; the default is [`Self::ota_start`].
    fn ota_start_from(&mut self, _app_link: bool) -> OtaStart {
        self.ota_start()
    }
    /// The UF2 bootloader version token (`0.9.2-OTAFIX2.3-BP1.4`, `gdfu-...`), if known.
    fn bootloader_version(&self) -> Option<&str> {
        None
    }
    /// Which GDFU bootloader the chip has. Called only when a command asks: it may read the whole
    /// bootloader.
    fn gdfu_bootloader(&mut self) -> GdfuBootloader {
        GdfuBootloader::None
    }
    /// `stop ota`.
    fn ota_stop(&mut self) -> OtaStop {
        OtaStop::NotSupported
    }
    /// `get pm`: writes the light-sleep statistics (the `> ...` reply without a newline); false on
    /// a build with no light sleep.
    fn pm_stats(&mut self, _out: &mut dyn fmt::Write) -> bool {
        false
    }
    /// `powersaving on|off` on a light-sleep build: applies the setting at once (it is also read
    /// from the stored settings after every step).
    fn pm_set_powersaving(&mut self, _on: bool) {}
    /// Seconds left of the awake window that keeps light sleep off after boot and after each user
    /// action (0 when none is open).
    fn pm_window_remaining_s(&self) -> u32 {
        0
    }
    /// The PA fan's state, on a board with one; `None` on every other board, where `get fan`
    /// and `set fan ...` answer as for any unknown setting. Only with feature `pa-fan`.
    #[cfg(any(test, feature = "pa-fan"))]
    fn fan_status(&mut self) -> Option<FanStatus> {
        None
    }
    /// The generator for an extension's nonces
    /// ([`ExtEnv::tested_rng`](crate::extension::ExtEnv::tested_rng)); `None` if the platform has
    /// none. It must never hand out a block of 16 bytes that repeats the one before it: the node
    /// restarts instead.
    fn tested_rng(&mut self) -> Option<&mut dyn Rng> {
        None
    }
    /// Companion WiFi: the station has a DHCP lease (`get wifi.status`).
    fn wifi_connected(&self) -> bool {
        false
    }
    /// Companion WiFi: writes the station's IPv4 address as `a.b.c.d`; false without one
    /// (`get wifi.ip`).
    fn wifi_ip(&self, _out: &mut dyn fmt::Write) -> bool {
        false
    }
}

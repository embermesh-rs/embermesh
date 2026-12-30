//! What the CLI needs from the firmware: [`CliHost`] and the plain data around it.
//!
//! The CLI never touches hardware or storage. Everything it reads or changes goes through this
//! trait, and what must wait until the reply is out (storage writes, resets, advertisements)
//! is returned as [`Effects`](crate::effects::Effects). It is ZephCore's `CommonCLICallbacks`
//! plus the board, sensor, GPS and role hooks `CommonCLI` reaches for.
//!
//! Methods with a default body describe a feature a board or build may not have; the default
//! gives the reply ZephCore gives when the feature is compiled out.

use core::fmt;

use meshcore::identity::LocalIdentity;
use meshcore::time::{ClockError, TimeSource};

use super::offgrid::OffgridResult;
use super::region::RegionState;
use crate::bootloader::GdfuBootloader;
use crate::effects::ModemConfig;
use crate::ext::flood_retry::FloodRetryStats;
pub use crate::gps::guard::{AlertAccept, GpsGuard};
use crate::prefs::{BuildDefaults, NodePrefs};
use crate::roles::repeater::flood_filter::FloodDropStats;
use crate::tx_guard::TxGate;

/// Which firmware role is running the CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Repeater (`get role` replies `repeater`).
    Repeater,
    /// Room server (`room_server`).
    RoomServer,
    /// Companion (`companion`).
    Companion,
    /// Sensor (`sensor`).
    Sensor,
}

impl Role {
    /// The text of `get role`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Repeater => "repeater",
            Self::RoomServer => "room_server",
            Self::Companion => "companion",
            Self::Sensor => "sensor",
        }
    }
}

/// What `start dfu` does on this chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DfuSupport {
    /// ESP32-S3: reboot into the ROM download mode.
    Esp32S3,
    /// nRF52: reboot into the UF2 bootloader.
    Nrf52,
    /// Another ESP32: esptool resets the chip itself.
    EspOther,
    /// No bootloader the CLI can reach (nRF54L15, MG24, STM32WL: flash over SWD).
    None,
}

/// What `powersaving` does on this build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerSaving {
    /// ESP32 light-sleep build (`ZC_PM_LIGHT_SLEEP`): the host applies the setting.
    LightSleep,
    /// Nordic: always idles in System ON; the setting is only stored.
    Stored,
    /// `Board not supported` on `powersaving on`.
    Unsupported,
}

/// Build and board facts the CLI branches on (ZephCore's `CONFIG_*` and devicetree tests).
#[derive(Clone, Copy, Debug)]
pub struct CliCaps {
    /// The role.
    pub role: Role,
    /// Kconfig values the prefs defaults and ranges come from.
    pub build: BuildDefaults,
    /// The board has a `lora-tx-led` or `lora-tx-pwm-led`.
    pub radio_led: bool,
    /// The board has `led0` or `led1`.
    pub hb_led: bool,
    /// `start dfu` behaviour.
    pub dfu: DfuSupport,
    /// ESP32-S3 repeater and room server: the image has the WiFi OTA hotspot, so `ota.ap`
    /// exists. The uplink images update over their WiFi station and have none.
    pub ota_hotspot: bool,
    /// `powersaving` behaviour.
    pub power_saving: PowerSaving,
    /// nRF52: `get pwrmgt.*` are supported (VBUS detection, boot voltage).
    pub pwrmgt: bool,
    /// The build has auto-shutdown (`CONFIG_ZEPHCORE_AUTO_SHUTDOWN_MILLIVOLTS` above 0).
    pub auto_shutdown: bool,
    /// Companion WiFi (`CONFIG_ZEPHCORE_COMPANION_WIFI`): the `wifi.*` commands exist.
    pub companion_wifi: bool,
    /// The battery curve's 100 % point in mV (`battery_curve_default.ocv_mv[0]`).
    pub battery_full_mv: u16,
    /// The board can rotate its panel (`MC_DISPLAY_ROTATE_SUPPORTED` with a display).
    pub display_rotate: bool,
    /// The build has a display driver (`set display.rotate` otherwise says `Error: no display`).
    pub display: bool,
    /// Repeater build (`ZEPHCORE_REPEATER`): `get buzzer` / `set buzzer` are compiled out.
    pub buzzer: bool,
    /// An incoming message turns the screen on unless `wake_on_msg` is off, so the companion's
    /// `screen.wake` exists.
    pub screen_wake: bool,
}

impl CliCaps {
    /// Cells in series of the board's battery pack, from its full voltage (about 4.2 V a cell); at
    /// least 1.
    pub const fn battery_cells(&self) -> u8 {
        const CELL_FULL_MV: u16 = 4200;
        // At most 16: the sum saturates at `u16::MAX`.
        let n = self.battery_full_mv.saturating_add(CELL_FULL_MV / 2) / CELL_FULL_MV;
        if n == 0 { 1 } else { n as u8 }
    }

    /// A repeater on the XIAO nRF52840 build.
    pub fn repeater() -> Self {
        Self {
            role: Role::Repeater,
            build: BuildDefaults::default(),
            radio_led: true,
            hb_led: true,
            dfu: DfuSupport::Nrf52,
            ota_hotspot: false,
            power_saving: PowerSaving::Stored,
            pwrmgt: true,
            auto_shutdown: true,
            companion_wifi: false,
            battery_full_mv: crate::ext::battery_curve::OCV_GENERIC[0],
            display_rotate: false,
            display: false,
            buzzer: false,
            screen_wake: false,
        }
    }
}

/// One repeater neighbour (`NeighbourInfo`; an entry with `heard_timestamp` 0 is empty).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Neighbor {
    /// Public key.
    pub pub_key: [u8; 32],
    /// When it was last heard, wall-clock seconds.
    pub heard_timestamp: u32,
    /// SNR times four.
    pub snr: i8,
}

/// `stats-core` data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoreStats {
    /// Battery, mV.
    pub battery_mv: u16,
    /// Uptime, seconds.
    pub uptime_secs: u32,
    /// Error flags.
    pub errors: u16,
    /// Packets queued for transmission.
    pub queue_len: u32,
}

/// `stats-radio` data.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RadioStats {
    /// Noise floor, dBm.
    pub noise_floor: i16,
    /// RSSI of the last packet, dBm.
    pub last_rssi: i16,
    /// SNR of the last packet, dB.
    pub last_snr: f32,
    /// Seconds spent transmitting.
    pub tx_air_secs: u32,
    /// Seconds spent receiving.
    pub rx_air_secs: u32,
}

/// `get radio.active` data: the radio as it runs, and the transmit guard.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RadioActive {
    /// The preset and TX power the radio runs, if known.
    pub modem: Option<(ModemConfig, i8)>,
    /// The transmit gate.
    pub gate: TxGate,
    /// Frames refused while the gate was closed, since boot.
    pub blocked: u32,
    /// Packet-status reads retried, and frames delivered with RSSI raw 0, since boot.
    pub diag: (u32, u32),
    /// The RX duty-cycle state (EmberMesh-only `dc:` field).
    pub dc: DcState,
    /// Restarts of a radio chip that did not work, since boot, and the reason for the last.
    pub restarts: (u32, &'static str),
}

/// The RX duty-cycle state shown by `get radio.active`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DcState {
    /// The chip is duty-cycling its RX.
    On,
    /// Continuous RX.
    #[default]
    Off,
    /// Duty cycle is wanted but not viable at this modem setting (short preamble or wake over
    /// budget): continuous RX. EmberMesh-only.
    Fallback,
    /// `rx_dc` is set but this role ignores it (repeater, room server, KISS) and listens
    /// continuously.
    ForcedOff,
}

impl DcState {
    /// The text after `dc:`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Fallback => "fallback",
            Self::ForcedOff => "forced-off",
        }
    }
}

/// `stats-packets` data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PacketStats {
    /// Packets received by the radio.
    pub recv: u32,
    /// Packets sent by the radio.
    pub sent: u32,
    /// Flood packets sent.
    pub flood_tx: u32,
    /// Direct packets sent.
    pub direct_tx: u32,
    /// Flood packets received.
    pub flood_rx: u32,
    /// Direct packets received.
    pub direct_rx: u32,
    /// Receive errors.
    pub recv_errors: u32,
}

/// The GPS duty-cycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpsState {
    /// Powered off.
    Off,
    /// On, asleep between fixes.
    Standby,
    /// Searching.
    Acquiring,
    /// Any other state value.
    Unknown,
}

/// What `gps`, `get gps` need from the GPS manager.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpsInfo {
    /// Duty-cycle state.
    pub state: GpsState,
    /// Satellites in the solution.
    pub satellites: u32,
    /// Seconds since the last fix.
    pub last_fix_age_s: u32,
    /// Seconds to the next wake (0 when unknown).
    pub next_search_s: u32,
    /// Seconds into the current acquire window while acquiring, else 0 (`gps fix`'s `acq`).
    pub acquiring_s: u32,
    /// The validated fix is live: still acquiring, and the fix at most 2000 ms old (ZephCore
    /// `fix_live`, 1 Hz NMEA).
    pub fix_live: bool,
    /// Last known position in nano-degrees (latitude, longitude), if there has been a fix.
    pub position_ndeg: Option<(i64, i64)>,
}

/// What `gps fix_stats` reports: how long fixes take and how many windows in a row did or did
/// not end in one (upstream `LocationProvider::FixStats`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpsFixStats {
    /// Time to first fix of the last window that got one, milliseconds.
    pub last_ttff_ms: u32,
    /// The longest time to first fix since boot, milliseconds; 0 until there has been a fix.
    pub max_ttff_ms: u32,
    /// Consecutive windows that ended in a fix.
    pub consecutive_fixes: u32,
    /// Consecutive windows that ended without one.
    pub consecutive_misses: u32,
}

/// Characters of the WPA2 key of the ESP32-S3 OTA hotspot (`ota.ap password`).
pub const OTA_AP_KEY_LEN: usize = 16;

/// A one-session WPA2 key of the OTA hotspot, ASCII. Its `Debug` hides it: it may only reach the
/// `start ota` reply.
#[derive(Clone, PartialEq, Eq)]
pub struct OtaApKey(pub [u8; OTA_AP_KEY_LEN]);

impl Drop for OtaApKey {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

impl OtaApKey {
    /// The key as text (`?` if it is not ASCII, which a key made by the firmware never is).
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.0).unwrap_or("?")
    }
}

impl core::fmt::Debug for OtaApKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("OtaApKey(..)")
    }
}

/// The `start ota` reply for [`OtaStart::WifiStarted`]: ZephCore's `Started: http://a.b.c.d/update`,
/// then, in parentheses, this port's additions: the hotspot's one-session WPA2 key, and a warning
/// when a build without an OTA key accepts unsigned updates from an unauthenticated network.
#[derive(Clone, Debug)]
pub struct OtaStartedReply {
    /// The server address.
    pub addr: [u8; 4],
    /// The hotspot's WPA2 key.
    pub wpa2_key: Option<OtaApKey>,
    /// Warn that unsigned updates are accepted.
    pub unsigned: bool,
}

impl core::fmt::Display for OtaStartedReply {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let [a, b, c, d] = self.addr;
        write!(f, "Started: http://{a}.{b}.{c}.{d}/update")?;
        match (self.wpa2_key.as_ref(), self.unsigned) {
            (None, false) => Ok(()),
            (Some(k), false) => write!(f, " (WPA2 key {})", k.as_str()),
            (None, true) => f.write_str(" (WARNING: dev build, unsigned updates accepted)"),
            // Not produced today (a WPA2 hotspot is not unauthenticated, so the firmware does
            // not warn then); kept so any combination reads correctly.
            (Some(k), true) => write!(
                f,
                " (WPA2 key {}; WARNING: dev build, unsigned updates accepted)",
                k.as_str()
            ),
        }
    }
}

/// The reply to `start ota` or `stop ota` for an outcome, and the reboot it schedules: one
/// mapping for every CLI (the shared one and the observer's). `Display` writes the reply text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OtaReply {
    /// `start ota`.
    Start(OtaStart),
    /// `stop ota`.
    Stop(OtaStop),
}

impl OtaReply {
    /// The reboot the reply schedules, if any.
    pub fn reboot(&self) -> Option<crate::effects::RebootKind> {
        use crate::effects::RebootKind;
        match *self {
            Self::Start(OtaStart::RebootToDfu | OtaStart::RebootToGdfu { .. }) => {
                Some(RebootKind::BleOta)
            }
            Self::Start(OtaStart::WifiStarted { reboot: true, .. }) => Some(RebootKind::WifiOta),
            Self::Stop(OtaStop::WifiStopped { reboot: true }) => Some(RebootKind::Normal),
            _ => None,
        }
    }
}

impl core::fmt::Display for OtaReply {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Start(s) => match s {
                OtaStart::RebootToDfu => f.write_str("OK - rebooting to BLE OTA DFU"),
                // `OK: 0x%08lx`: lower-case hex, 8 digits.
                OtaStart::RebootToGdfu { target_id } => write!(f, "OK: 0x{target_id:08x}"),
                OtaStart::WifiStarted {
                    addr,
                    wpa2_key,
                    unsigned,
                    ..
                } => OtaStartedReply {
                    addr: *addr,
                    // The copy wipes itself when the temporary drops.
                    wpa2_key: wpa2_key.clone(),
                    unsigned: *unsigned,
                }
                .fmt(f),
                OtaStart::WifiAlready => f.write_str("OTA already active"),
                OtaStart::WifiError(e) => write!(f, "Error starting OTA: {e}"),
                OtaStart::WifiStationOff => f.write_str(
                    "Error starting OTA: WiFi is off - set uplink.wifi.ssid, uplink.wifi.psk, \
                     uplink.enable on, then reboot",
                ),
                OtaStart::WifiNoAddress => f.write_str(
                    "Error starting OTA: WiFi not connected - check uplink.wifi.ssid, \
                     uplink.wifi.psk and get uplink.status",
                ),
                OtaStart::BleOpened(s) => write!(f, "BLE OTA open for {s} s"),
                OtaStart::BleAlready(s) => write!(f, "BLE OTA already open ({s} s left)"),
                OtaStart::BleError(e) => write!(f, "Error starting BLE OTA: {e}"),
                OtaStart::Unavailable => f.write_str("Err: no OTA in this build - flash over USB"),
            },
            Self::Stop(s) => f.write_str(match s {
                OtaStop::WifiStopped { .. } => "OTA stopped",
                OtaStop::BleClosed => "BLE OTA closed",
                OtaStop::NotActive => "OTA not active",
                OtaStop::NotSupported => "Not supported",
            }),
        }
    }
}

/// Outcome of `start ota`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OtaStart {
    /// nRF52: reboot into BLE OTA DFU (the CLI schedules the reboot).
    RebootToDfu,
    /// nRF52 with the GDFU bootloader: reboot into its GFSK radio DFU (the CLI schedules the
    /// reboot). The reply names the ID the bootloader beacons (FICR `DEVICEADDR[0]`).
    RebootToGdfu {
        /// FICR `DEVICEADDR[0]`.
        target_id: u32,
    },
    /// ESP32: the WiFi OTA server is up (or will be after the reboot) at this IPv4 address.
    WifiStarted {
        /// The server address.
        addr: [u8; 4],
        /// The board must reboot into OTA mode first (the CLI schedules the reboot).
        reboot: bool,
        /// The hotspot's one-session WPA2 key (`ota.ap password`); `None` for an open one.
        wpa2_key: Option<OtaApKey>,
        /// The build has no OTA key and takes unsigned updates from an unauthenticated network:
        /// the reply warns.
        unsigned: bool,
    },
    /// The WiFi OTA server is already running.
    WifiAlready,
    /// ESP32 companion: the BLE OTA window is open for this many seconds.
    BleOpened(u32),
    /// The BLE OTA window is already open with this many seconds left.
    BleAlready(u32),
    /// Starting the WiFi OTA server failed with this errno.
    WifiError(i32),
    /// ESP32 uplink images, which update over the WiFi station only: the station does not run
    /// this boot (the uplink is off, or was turned on without a reboot).
    WifiStationOff,
    /// ESP32 uplink images: the WiFi station has no network address (not joined yet, or wrong
    /// credentials).
    WifiNoAddress,
    /// Opening the BLE OTA window failed with this errno.
    BleError(i32),
    /// No OTA path in this build; nothing reboots.
    Unavailable,
}

/// Outcome of `stop ota`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaStop {
    /// The WiFi OTA server was stopped.
    WifiStopped {
        /// The board must reboot to leave OTA mode (the CLI schedules the reboot).
        reboot: bool,
    },
    /// The BLE OTA window was closed.
    BleClosed,
    /// Nothing was open.
    NotActive,
    /// Not supported in this build.
    NotSupported,
}

/// Why a display rotation was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RotateError {
    /// The panel cannot rotate.
    NotSupported,
    /// The driver failed with this errno.
    Failed(i32),
}

/// A setting's current value as text (sensor settings are short).
pub type SettingValue = heapless::String<32>;

/// The firmware's side of the CLI.
pub trait CliHost {
    /// Build and board facts.
    fn caps(&self) -> &CliCaps;
    /// The live prefs.
    fn prefs(&self) -> &NodePrefs;
    /// The live prefs, to change; the CLI adds [`SaveMask::PREFS`](crate::effects::SaveMask) to
    /// the effects when it does.
    fn prefs_mut(&mut self) -> &mut NodePrefs;
    /// Firmware version (`ver`).
    fn firmware_version(&self) -> &str;
    /// Firmware build date (`ver`).
    fn build_date(&self) -> &str;
    /// Board manufacturer name (`board`).
    fn manufacturer_name(&self) -> &str;
    /// The node identity.
    fn identity(&self) -> &LocalIdentity;
    /// Whether `get prv.key` may answer. When false the command replies as if compiled out
    /// (`??: prv.key`). Callers must wipe their reply `String` after a `get prv.key` reply: it
    /// holds the private key as hex (the CLI's own buffers are wiped).
    fn private_key_export_allowed(&self) -> bool {
        true
    }
    /// Whether `set prv.key` may run. When false the command replies as if compiled out
    /// (`unknown config: prv.key <arg>`).
    fn private_key_import_allowed(&self) -> bool {
        true
    }
    /// Stages a new identity (`set prv.key`); persisted on [`SaveMask::IDENTITY`], used after the
    /// reboot. The companion also adopts it in RAM.
    ///
    /// [`SaveMask::IDENTITY`]: crate::effects::SaveMask::IDENTITY
    fn stage_identity(&mut self, id: LocalIdentity);

    /// Wall-clock seconds.
    fn clock_now(&self) -> u32;
    /// Sets the wall clock. A [`TimeSource::Manual`] set must also run ZephCore's
    /// `time_sync_report(TIME_SYNC_CLI)` and `MeshTimeSync::noteManualSync`. The CLI calls it
    /// with an earlier time too: the clock slews to it instead of stepping back, and only
    /// `clkreboot` ([`TimeSource::ClockReboot`]) steps back.
    fn clock_set(&mut self, secs: u32, src: TimeSource) -> Result<(), ClockError>;
    /// The firmware's build day, Unix seconds (`FIRMWARE_BUILD_EPOCH`): `time` and `clock sync`
    /// refuse to set the clock to an earlier time than that. 0 refuses nothing.
    fn build_epoch(&self) -> u32;

    /// Battery voltage in mV, 0 when there is no reading.
    fn battery_mv(&mut self) -> u16;
    /// VBUS detect: `None` when the chip has none (`n/a`).
    fn usb_powered(&self) -> Option<bool> {
        None
    }
    /// Solar charger line: `None` when the board has none.
    fn solar_charger_active(&self) -> Option<bool> {
        None
    }
    /// The same external-power signal the low-battery shutdown checks.
    fn external_powered(&mut self) -> bool {
        false
    }
    /// Charger line (no board reports one yet).
    fn charger_active(&self) -> bool {
        false
    }
    /// This boot's hardware reset cause as text (`get pwrmgt.bootreason`).
    fn reset_reason(&self) -> &str {
        "?"
    }
    /// The shutdown reason as text: `User Request`, `Low Voltage` or `None`.
    fn shutdown_reason(&self) -> &str {
        "None"
    }
    /// Battery voltage sampled at boot, mV (nRF52).
    fn boot_voltage_mv(&self) -> u16 {
        0
    }
    /// The UF2 bootloader version token (`0.9.2-OTAFIX2.3-BP1.4`, `gdfu-...`), if the board knows it.
    fn bootloader_version(&self) -> Option<&str> {
        None
    }
    /// The ADC calibration multiplier in use; 0 when the board has no battery ADC.
    fn adc_multiplier(&self) -> f32 {
        0.0
    }
    /// Applies a new ADC multiplier; false if the board cannot.
    fn set_adc_multiplier(&mut self, _mult: f32) -> bool {
        false
    }

    /// Applies RX boosted gain live; false when the radio has no such feature.
    fn set_rx_boosted_gain(&mut self, _on: bool) -> bool {
        false
    }
    /// Routes receive through the external FEM's LNA; false when unsupported.
    fn set_fem_rx_gain(&mut self, _on: bool) -> bool {
        false
    }
    /// The PA fan's state (`get fan`), on a board with one; `None` makes `get fan` and
    /// `set fan ...` fall through to the replies for an unknown setting. Only with feature
    /// `pa-fan`.
    #[cfg(any(test, feature = "pa-fan"))]
    fn fan_status(&mut self) -> Option<crate::board::FanStatus> {
        None
    }
    /// LR2021 side detectors (`sfs` empty clears); false when the radio refuses the set.
    fn config_side_detectors(&mut self, _sfs: &[u8]) -> bool {
        false
    }
    /// The contention estimate (`get txdelay`), -1 when unknown.
    fn contention_estimate(&self) -> f32 {
        -1.0
    }
    /// The listen-before-talk window in slots (`get txdelay`), 0 when unknown.
    fn lbt_window_slots(&self) -> u32 {
        0
    }
    /// Duty-cycle RX restarts (`get dc.restarts`).
    fn duty_cycle_restarts(&self) -> u32 {
        0
    }
    /// Writes the adaptive-CAD status (without the `> ` prefix) within `cap` bytes; false when
    /// the radio has none (`not available`).
    fn format_cad_status(&mut self, _out: &mut dyn fmt::Write, _cap: usize) -> bool {
        false
    }
    /// Writes the listen-before-talk outcomes (`get lbt.stats`, without the `> ` prefix) within
    /// `cap` bytes; false when there are none (`not available`).
    fn format_lbt_stats(&mut self, _out: &mut dyn fmt::Write, _cap: usize) -> bool {
        false
    }
    /// Writes the carrier frequency error; false when the radio cannot measure it.
    fn format_freq_error(&mut self, _out: &mut dyn fmt::Write, _cap: usize) -> bool {
        false
    }
    /// Pushes the CAD prefs to the radio, then copies the radio's operating offset and base back
    /// into the prefs (`applyCadPrefs`).
    fn apply_cad_prefs(&mut self) {}
    /// Clears the CAD probe statistics.
    fn reset_cad_stats(&mut self) {}

    /// Clears every statistics counter (`clear stats`).
    fn clear_stats(&mut self);

    /// Runs a `filter ...` command on the repeater's dead-pair filter, `base` being the bytes the
    /// request tag takes of a remote reply (the reply has the rest): the mask says what to save and the text is the reply. `None` if the line is not
    /// a filter command, which every other role answers (so the filter's code stays out of
    /// those images).
    fn filter_command(
        &mut self,
        _line: &[u8],
        _base: usize,
    ) -> Option<(crate::effects::SaveMask, &str)> {
        None
    }
    /// `stats-core` data; `None` replies `not available`.
    fn core_stats(&mut self) -> Option<CoreStats> {
        None
    }
    /// `stats-radio` data.
    fn radio_stats(&mut self) -> Option<RadioStats> {
        None
    }
    /// `get radio.active` data; `None` replies `not available`.
    fn radio_active(&mut self) -> Option<RadioActive> {
        None
    }
    /// `get mac.throttled`: datagrams not decrypted because their source hash spent its
    /// failure budget, since boot. `None` (no budget in this role) answers as an unknown key.
    fn mac_throttled(&self) -> Option<u32> {
        None
    }
    /// `get flood.retry.stats`: the flood resend counters. `None` answers as an unknown key.
    fn flood_retry_stats(&self) -> Option<FloodRetryStats> {
        None
    }
    /// `get flood.drop.stats`: floods the repeater did not forward. `None` (no forwarding in
    /// this role) answers as an unknown key.
    fn flood_drop_stats(&self) -> Option<FloodDropStats> {
        None
    }
    /// The transmit gate (see [`crate::tx_guard`]). The default is open.
    fn tx_gate(&self) -> TxGate {
        TxGate::Open
    }
    /// `stats-packets` data.
    fn packet_stats(&mut self) -> Option<PacketStats> {
        None
    }

    /// Neighbour table (repeater); `None` replies `not available`.
    fn neighbors(&self) -> Option<&[Neighbor]> {
        None
    }
    /// Clears every neighbour whose key starts with `key` (repeater only; a no-op elsewhere).
    fn remove_neighbor(&mut self, _key: &[u8]) {}

    /// The region map and `region load` state (server roles); `None` on a companion.
    fn regions(&mut self) -> Option<&mut RegionState> {
        None
    }
    /// The default flood scope changed: re-derive the transport key from the map's default region.
    fn default_region_changed(&mut self) {}

    /// Applies ACL permissions for a key prefix (`setperm`); false for invalid parameters. The
    /// host marks its contacts dirty.
    fn apply_permissions(&mut self, _pubkey: &[u8], _perms: u8) -> bool {
        false
    }
    /// Ends every shared (guest or read-only password) login of `role` in the ACL: its
    /// password changed.
    fn end_shared_logins(&mut self, _role: u8) {}
    /// Calls `f(permissions, public key)` for every ACL entry, in order.
    fn for_each_acl(&self, _f: &mut dyn FnMut(u8, &[u8; 32])) {}
    /// Writes exactly these bytes straight to the console, bypassing the reply (`get acl`). The CLI
    /// supplies the terminators ZephCore uses.
    fn console_write(&mut self, _bytes: &[u8]) {}
    /// A line with CRLF, for hosts and callers that do not need exact bytes.
    fn console_line(&mut self, line: &str) {
        self.console_write(line.as_bytes());
        self.console_write(b"\r\n");
    }
    /// Posts a system message to the room (`room.post`).
    fn room_post(&mut self, _msg: &str) {}

    /// Starts or stops packet logging (`log start` / `log stop`).
    fn set_logging(&mut self, _on: bool) {}
    /// Erases the log file.
    fn erase_log(&mut self) {}
    /// Dumps the log file to the console.
    fn dump_log(&mut self) {}

    /// Sensor settings: how many there are.
    fn sensor_num_settings(&self) -> usize {
        0
    }
    /// Name of setting `i`.
    fn sensor_setting_name(&self, _i: usize) -> Option<&str> {
        None
    }
    /// Value of setting `i`.
    fn sensor_setting_value(&self, _i: usize) -> Option<SettingValue> {
        None
    }
    /// Value of the setting called `key`.
    fn sensor_setting_by_key(&self, _key: &str) -> Option<SettingValue> {
        None
    }
    /// Sets a setting; false if there is none called `key`.
    fn sensor_set_setting(&mut self, _key: &str, _value: &str) -> bool {
        false
    }
    /// A GPS module was found.
    fn gps_detected(&self) -> bool {
        false
    }
    /// The GPS is switched on.
    fn gps_enabled(&self) -> bool {
        false
    }
    /// The GPS state, if it has been probed.
    fn gps_info(&self) -> Option<GpsInfo> {
        None
    }
    /// The sensors' latitude and longitude (`gps setloc`).
    fn sensor_position(&self) -> (f64, f64) {
        (0.0, 0.0)
    }
    /// The board's GPIO word (`io` on a sensor, `MainBoard::getGpio`); 0 where there is none.
    fn gpio(&mut self) -> u32 {
        0
    }
    /// Writes the board's GPIO word (`io <hex>`, `MainBoard::setGpio`); ignored where there is
    /// none.
    fn set_gpio(&mut self, _v: u32) {}
    /// Wakes the GPS or extends its window (`gps sync`).
    fn gps_request_fresh_fix(&mut self) {}
    /// Starts one acquisition, switching the GPS on if it is off (`gps once`); false when this
    /// board's GPS cannot.
    fn gps_start_once(&mut self) -> bool {
        false
    }
    /// Applies the first-fix (cold start) window live, seconds, 0 = no limit (`gps firstfix`).
    fn gps_set_first_fix_timeout_sec(&mut self, _sec: u32) {}
    /// The fix statistics (`gps fix_stats`).
    fn gps_fix_stats(&self) -> GpsFixStats {
        GpsFixStats::default()
    }
    /// Receiver liveness after `req:<n> ` (`gps diag`), within `cap` bytes.
    fn gps_format_diagnostics(&mut self, _out: &mut dyn fmt::Write, _cap: usize) {}
    /// The module-configuration report after `> ` (`get gps diag`), within `cap` bytes.
    fn gps_diag_report(&mut self, _out: &mut dyn fmt::Write, _cap: usize) {}
    /// Arms or disarms module-configuration diagnostics (`set gps diag`).
    fn gps_set_diag(&mut self, _on: bool) {}
    /// Sets the standby threshold (applies at the next standby).
    fn gps_set_standby_max_sec(&mut self, _sec: u32) {}
    /// Applies a GPS duty interval live.
    fn gps_set_poll_interval_sec(&mut self, _sec: u32) {}
    /// The duty interval now in force (0 = always on).
    fn gps_poll_interval_sec(&self) -> u32 {
        0
    }
    /// Runs `f` on the GPS guard (`gps guard`, `gps fence`, `gps ref`); false, without running
    /// it, on a board without a GPS, which has no guard. Only with feature `gps-guard`.
    #[cfg(any(test, feature = "gps-guard"))]
    fn gps_guard(&mut self, _f: &mut dyn FnMut(&mut GpsGuard)) -> bool {
        false
    }
    /// Writes the GPS guard's status (`gps guard`, after `> `). Only with feature `gps-guard`.
    #[cfg(any(test, feature = "gps-guard"))]
    fn gps_guard_status(&mut self, _out: &mut dyn fmt::Write) {}
    /// `gps guard accept`: takes the alerted GPS time and sets the clock from it. Only with
    /// feature `gps-guard`.
    #[cfg(any(test, feature = "gps-guard"))]
    fn gps_guard_accept(&mut self) -> AlertAccept {
        AlertAccept::NoAlert
    }
    /// `CONFIG_ZEPHCORE_GPS_POLL_INTERVAL_SEC` for the role (`set gps duty default`).
    fn default_gps_interval_sec(&self) -> u32 {
        self.caps().build.gps_poll_interval_sec
    }

    /// `get pm`: writes the light-sleep statistics; false when there is no light sleep.
    fn format_pm_stats(&mut self, _out: &mut dyn fmt::Write, _cap: usize) -> bool {
        false
    }
    /// Applies the powersaving setting (light-sleep builds).
    fn pm_set_powersaving(&mut self, _on: bool) {}
    /// Seconds left of the console window that keeps light sleep off.
    fn pm_console_window_remaining_s(&self) -> u32 {
        0
    }

    /// Which GDFU bootloader the chip has (`start gdfu.proxy`).
    fn gdfu_bootloader(&mut self) -> GdfuBootloader {
        GdfuBootloader::None
    }
    /// Server roles: the low battery holds the node in eco.
    fn low_battery_auto_eco(&self) -> bool {
        false
    }
    /// `start ota`.
    fn ota_start(&mut self) -> OtaStart {
        OtaStart::Unavailable
    }
    /// `stop ota`.
    fn ota_stop(&mut self) -> OtaStop {
        OtaStop::NotSupported
    }

    /// The local advert interval pref changed: re-arm the timer.
    fn update_advert_timer(&mut self) {}
    /// The flood advert interval pref changed: re-arm the timer.
    fn update_flood_advert_timer(&mut self) {}

    /// Applies the master LED switch.
    fn set_leds_disabled(&mut self, _disabled: bool) {}
    /// Applies the activity-LED mode.
    fn set_leds_radio_mode(&mut self, _mode: u8) {}
    /// Applies the heartbeat-LED mode.
    fn set_leds_hb_mode(&mut self, _mode: u8) {}
    /// Applies the LED brightness in percent.
    fn set_led_brightness_pct(&mut self, _pct: u8) {}
    /// The board has a vibration motor.
    fn buzzer_has_vibrate(&self) -> bool {
        false
    }
    /// Applies the buzzer mode (0 silent, 1 sound+vib, 2 vibrate, 3 sound).
    fn set_buzzer_mode(&mut self, _mode: u8) {}
    /// The live panel state (`get display.rotate`).
    fn display_is_rotated(&self) -> bool {
        false
    }
    /// Rotates the panel.
    fn set_display_rotated(&mut self, _on: bool) -> Result<(), RotateError> {
        Err(RotateError::NotSupported)
    }
    /// Whether the joystick axes are swapped now.
    fn input_is_flipped(&self) -> bool {
        false
    }
    /// Swaps the joystick axes.
    fn set_input_flipped(&mut self, _on: bool) {}

    /// Mesh time sync is built in (`get meshtimesync`, `set meshtimesync`).
    fn mesh_time_sync_available(&self) -> bool {
        false
    }
    /// Writes the mesh time-sync status within `cap` bytes.
    fn format_mesh_time_sync(
        &mut self,
        _out: &mut dyn fmt::Write,
        _cap: usize,
        _now: u32,
        _enabled: bool,
    ) {
    }

    /// Companion: `get repeat` / `set repeat` are off-grid mode.
    fn has_offgrid_mode(&self) -> bool {
        false
    }
    /// Off-grid mode is on now.
    fn is_offgrid_active(&self) -> bool {
        false
    }
    /// Turns off-grid mode on or off and retunes the radio live, as the device toggle does.
    fn set_offgrid_mode(&mut self, _on: bool) -> OffgridResult {
        OffgridResult::Unchanged
    }

    /// Companion: the virtual contact was switched on or off.
    fn vcontact_changed(&mut self, _enabled: bool) {}
    /// Companion WiFi: the station has an address; writes it. False when not connected.
    fn wifi_ip(&self, _out: &mut dyn fmt::Write) -> bool {
        false
    }
    /// Companion WiFi: the link is up.
    fn wifi_connected(&self) -> bool {
        false
    }
    /// The reply being built carries a secret (`get prv.key`, `get wifi.pwd`): the companion
    /// sends it to trusted links only. Default: nothing.
    fn note_secret_reply(&mut self) {}
    /// Companion WiFi: whether `get wifi.pwd` may answer. False for the app's CLI over TCP,
    /// which has no authentication, and for a remote contact; the command then replies
    /// [`WIFI_PWD_REFUSED`].
    ///
    /// [`WIFI_PWD_REFUSED`]: crate::cli::WIFI_PWD_REFUSED
    fn wifi_password_readable(&self) -> bool {
        true
    }
    /// Whether `start dfu`, `poweroff` and `shutdown` may run. False for the app's CLI over TCP,
    /// which has no authentication; the command then replies [`HALT_REFUSED_OVER_WIFI`].
    ///
    /// [`HALT_REFUSED_OVER_WIFI`]: crate::cli::HALT_REFUSED_OVER_WIFI
    fn halt_allowed(&self) -> bool {
        true
    }
    /// Whether `erase` (factory reset) may run. False for the app's CLI over TCP, which has no
    /// authentication; the command then replies [`REFUSED_OVER_WIFI`].
    ///
    /// [`REFUSED_OVER_WIFI`]: crate::cli::REFUSED_OVER_WIFI
    fn factory_reset_allowed(&self) -> bool {
        true
    }
}

//! Node preferences (ZephCore `helpers/NodePrefs.h`, `PrefsJson.cpp`).
//!
//! [`NodePrefs`] is ZephCore's one unified preferences struct. [`json`] holds the `prefs.json`
//! schemas for the companion and the server roles (repeater, room server), and [`legacy`] reads
//! the frozen binary files (`new_prefs`, `repeater/prefs`) that ZephCore and Arduino MeshCore
//! wrote before `prefs.json` existed.
//!
//! ZephCore reads some defaults from Kconfig; those are collected in [`BuildDefaults`], whose
//! [`Default`] is the XIAO nRF52840 build (`SOC_SERIES_NRF52`, no external PA, no light sleep).

use core::ops::RangeInclusive;

use crate::cli::offgrid::offgrid_active;
use crate::ext::low_batt::Limits;

pub mod json;
pub mod legacy;

#[cfg(test)]
pub(crate) mod golden;

/// Default LoRa frequency, MHz (`LoRaConfig::FREQ_MHZ`).
pub const DEFAULT_FREQ_MHZ: f32 = 869.618;
/// Default LoRa bandwidth, kHz (`LoRaConfig::BANDWIDTH_KHZ`).
pub const DEFAULT_BANDWIDTH_KHZ: f32 = 62.5;
/// Default spreading factor (`LoRaConfig::SPREADING_FACTOR`).
pub const DEFAULT_SPREADING_FACTOR: u8 = 7;
/// Default coding rate, 5..=8 (`LoRaConfig::CODING_RATE`).
pub const DEFAULT_CODING_RATE: u8 = 5;

/// Lowest accepted frequency, MHz (`ZC_RADIO_FREQ_MIN_MHZ`).
pub const RADIO_FREQ_MIN_MHZ: f32 = 150.0;
/// Highest accepted frequency, MHz (`ZC_RADIO_FREQ_MAX_MHZ`).
pub const RADIO_FREQ_MAX_MHZ: f32 = 2500.0;
/// Lowest accepted bandwidth, kHz (`ZC_RADIO_BW_MIN_KHZ`).
pub const RADIO_BW_MIN_KHZ: f32 = 7.0;
/// `CAD_CEILING_MIN_S`, `CAD_CEILING_MAX_S`, `CAD_CEILING_DEFAULT_S` (ZephCore 1.18.3
/// `cad.ceiling`, kept for the prefs round trip).
pub const CAD_CEILING_MIN_S: u8 = 5;
/// See [`CAD_CEILING_MIN_S`].
pub const CAD_CEILING_MAX_S: u8 = 59;
/// See [`CAD_CEILING_MIN_S`].
pub const CAD_CEILING_DEFAULT_S: u8 = 15;
/// Largest airtime factor a setter or the loader accepts, a 10 % duty cycle
/// (`ZC_AIRTIME_FACTOR_MAX`).
pub const AIRTIME_FACTOR_MAX: f32 = 9.0;

/// The build's radio: which frequencies ([`radio_freq_valid`]) and LoRa bandwidths
/// ([`radio_bw_valid`]) it has.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RadioKind {
    /// An SX126x: 7.81 to 500 kHz.
    #[default]
    Sx126x,
    /// An LR1110: 10.4 to 500 kHz. It has no 7.8 kHz.
    Lr1110,
    /// An LR2021 (`CONFIG_ZEPHCORE_RADIO_LR2021`): 31.25 kHz and up, with the wide ones.
    Lr2021,
}

impl RadioKind {
    /// The carrier ranges its driver takes, MHz.
    pub const fn freq_ranges(self) -> &'static [RangeInclusive<f32>] {
        match self {
            Self::Sx126x | Self::Lr1110 => &[150.0..=960.0],
            Self::Lr2021 => &[150.0..=960.0, 1900.0..=2500.0],
        }
    }

    /// [`freq_ranges`](Self::freq_ranges) as the replies name them.
    pub const fn freq_range_str(self) -> &'static str {
        match self {
            Self::Sx126x | Self::Lr1110 => "150-960",
            Self::Lr2021 => "150-960 or 1900-2500",
        }
    }
}

/// Whether this build's radio can tune to `mhz`. A NaN is refused.
///
/// Every setter and the loader use it: a frequency the driver refuses would leave the radio on
/// another preset than the one asked for.
pub fn radio_freq_valid(mhz: f32, radio: RadioKind) -> bool {
    radio.freq_ranges().iter().any(|r| r.contains(&mhz))
}

/// Whether `khz` is a LoRa bandwidth this build's radio has (ZephCore `zcRadioBwValid`).
///
/// LoRa bandwidths are a fixed set, named by their whole-kHz part as ZephCore's radio adapter
/// names them: 7.8 and 7.81 are 7, 62.5 is 62. A value in range but outside the set (42, 100),
/// or one the radio lacks, is refused by every setter and the loader instead of running as
/// something else. `bw_max_khz` is the build's `ZC_RADIO_BW_MAX_KHZ`; `radio` is the radio's
/// bandwidth set. A NaN is refused.
pub fn radio_bw_valid(khz: f32, bw_max_khz: f32, radio: RadioKind) -> bool {
    if !(khz >= RADIO_BW_MIN_KHZ && khz <= bw_max_khz) {
        return false;
    }
    let floor = match radio {
        RadioKind::Sx126x => 7,
        RadioKind::Lr1110 => 10,
        RadioKind::Lr2021 => 31,
    };
    // Truncated to whole kHz, as ZephCore's `(unsigned)khz`; in range, so it fits.
    let whole = khz as u32;
    if whole < floor {
        return false;
    }
    match whole {
        7 | 10 | 15 | 20 | 31 | 41 | 62 | 125 | 250 | 500 => true,
        200 | 203 | 400 | 406 | 800 | 812 | 1000 => radio == RadioKind::Lr2021,
        _ => false,
    }
}

/// The chip bandwidth, in Hz, that a bandwidth in kHz names (ZephCore `bw_khz_to_enum` then
/// `bandwidth_to_hz`): the whole-kHz part picks one of the LoRa bandwidths, so a typed 7.8,
/// 10.4, 15.6, 20.8, 31.25, 41.7 or 62.5 runs as the chip's 7 812, 10 417, 15 625, 20 833,
/// 31 250, 41 667 or 62 500 Hz. `None` for a value that names no LoRa bandwidth.
pub fn lora_bw_hz(khz: f32) -> Option<u32> {
    if !(0.0..65_536.0).contains(&khz) {
        return None;
    }
    Some(match khz as u32 {
        7 => 7_812,
        10 => 10_417,
        15 => 15_625,
        20 => 20_833,
        31 => 31_250,
        41 => 41_667,
        62 => 62_500,
        125 => 125_000,
        250 => 250_000,
        500 => 500_000,
        200 | 203 => 203_000,
        400 | 406 => 406_000,
        800 | 812 => 812_000,
        1000 => 1_000_000,
        _ => return None,
    })
}

/// `TELEM_MODE_ALLOW_ALL`: highest telemetry mode.
pub const TELEM_MODE_ALLOW_ALL: u8 = 2;
/// `ADVERT_LOC_NONE`.
pub const ADVERT_LOC_NONE: u8 = 0;
/// `ADVERT_LOC_PREFS`.
pub const ADVERT_LOC_PREFS: u8 = 2;
/// `LOOP_DETECT_MINIMAL`.
pub const LOOP_DETECT_MINIMAL: u8 = 1;
/// `LOOP_DETECT_MODERATE`.
pub const LOOP_DETECT_MODERATE: u8 = 2;
/// `LOOP_DETECT_STRICT`.
pub const LOOP_DETECT_STRICT: u8 = 3;
/// `CAD_OFFSET_MIN`.
pub const CAD_OFFSET_MIN: i8 = -8;
/// `CAD_OFFSET_MAX`.
pub const CAD_OFFSET_MAX: i8 = 12;
/// `LEDS_RADIO_MAX`.
pub const LEDS_RADIO_MAX: u8 = 3;
/// `LEDS_HB_MAX`.
pub const LEDS_HB_MAX: u8 = 3;
/// `EXTRA_SF_MAX`: LR2021 side-detector slots.
pub const EXTRA_SF_MAX: usize = 3;
/// `GPS_INTERVAL_MIN_SEC`.
pub const GPS_INTERVAL_MIN_SEC: u32 = 10;
/// `GPS_INTERVAL_MAX_SEC` (one week).
pub const GPS_INTERVAL_MAX_SEC: u32 = 604_800;
/// `GPS_STANDBY_MAX_DEFAULT_SEC`.
pub const GPS_STANDBY_MAX_DEFAULT_SEC: u32 = 3600;

/// ZephCore `RC_DUTY_MIN_S` (`radiacode_proto.h`): the shortest Radiacode read period, in seconds.
pub const RC_DUTY_MIN_SEC: u32 = 30;
/// ZephCore `RC_DUTY_MAX_S`: the longest Radiacode read period (one week).
pub const RC_DUTY_MAX_SEC: u32 = 604_800;
/// ZephCore `RC_DUTY_DEFAULT_S`: the default Radiacode read period.
pub const RC_DUTY_DEFAULT_SEC: u32 = 3600;

/// ZephCore `rc_clamp_duty`: 0 stays 0, anything else is clamped to the range.
pub fn clamp_rad_duty(s: u32) -> u32 {
    if s == 0 {
        0
    } else {
        s.clamp(RC_DUTY_MIN_SEC, RC_DUTY_MAX_SEC)
    }
}
/// The auto-shutdown default before 2026-09-25 (`AUTO_SHUTDOWN_OLD_DEFAULT_MV`).
pub const AUTO_SHUTDOWN_OLD_DEFAULT_MV: u16 = 3300;
/// `v_battery_alert_mv` sentinel: derive from the board's auto-shutdown threshold.
pub const BATTERY_ALERT_BOARD_DEFAULT: u16 = 0xFFFF;

/// Values ZephCore takes from Kconfig and the board; they seed defaults and sanitising.
///
/// [`Default`] is the XIAO nRF52840 build.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BuildDefaults {
    /// `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` (22, SX1262 max, when unset).
    pub tx_power_dbm: i8,
    /// `CONFIG_ZEPHCORE_MAX_TX_POWER_DBM`: ceiling applied when sanitising.
    pub max_tx_power_dbm: Option<i8>,
    /// `CONFIG_ZEPHCORE_ADMIN_PASSWORD`.
    pub admin_password: &'static str,
    /// `CONFIG_ZEPHCORE_GUEST_PASSWORD`.
    pub guest_password: &'static str,
    /// `CONFIG_ZEPHCORE_AUTO_SHUTDOWN_MILLIVOLTS` (3200 on nRF52, else 0 = off).
    pub auto_shutdown_mv: u16,
    /// `POWERSAVING_DEFAULT`: 1 only for a light-sleep ESP32 repeater or room server.
    pub powersaving_default: u8,
    /// `rxgain` (the radio's boosted RX gain) of a fresh node: on, except on a board whose
    /// receive path must not have it (the B&Q Station G2). A stored setting always wins.
    pub rx_boost_default: u8,
    /// `CONFIG_ZEPHCORE_GPS_POLL_INTERVAL_SEC`, the companion GPS duty.
    pub gps_poll_interval_sec: u32,
    /// `CONFIG_ZEPHCORE_REPEATER_GPS_INTERVAL_SEC`, the server GPS duty.
    pub repeater_gps_interval_sec: u32,
    /// `ZC_RADIO_BW_MAX_KHZ`: 500, or 1000 on LR2021 builds.
    pub bw_max_khz: f32,
    /// The board's radio.
    pub radio_kind: RadioKind,
}

impl Default for BuildDefaults {
    fn default() -> Self {
        Self {
            tx_power_dbm: 22,
            max_tx_power_dbm: None,
            admin_password: "password",
            guest_password: "",
            auto_shutdown_mv: 3200,
            powersaving_default: 0,
            rx_boost_default: 1,
            gps_poll_interval_sec: 300,
            repeater_gps_interval_sec: 172_800,
            bw_max_khz: 500.0,
            radio_kind: RadioKind::Sx126x,
        }
    }
}

/// Persisted node configuration, unified for all roles (`struct NodePrefs`).
///
/// Strings are fixed NUL-terminated buffers exactly as in ZephCore. Boolean-like fields stay
/// `u8` because a file can hold any byte and [`NodePrefs::sanitize`] decides what it means.
/// The reserved APC bytes and `guard` of the C struct are never written to `prefs.json` and are
/// not carried.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)] // Field names and meaning are those of ZephCore's `NodePrefs.h`.
pub struct NodePrefs {
    pub airtime_factor: f32,
    pub node_name: [u8; 32],
    pub node_lat: f64,
    pub node_lon: f64,
    pub password: [u8; 16],
    pub freq: f32,
    pub tx_power_dbm: i8,
    pub disable_fwd: u8,
    pub advert_interval: u8,
    pub flood_advert_interval: u8,
    pub rx_delay_base: f32,
    pub tx_delay_factor: f32,
    pub guest_password: [u8; 16],
    /// `ro_pass` (MeshCore 1.19 `ro_password`): the read-only password of the repeater and the
    /// sensor, "" for none (read-only logins disabled). The room server keeps it but does not use
    /// it, as upstream.
    pub ro_password: [u8; 16],
    pub direct_tx_delay_factor: f32,
    /// `zc.backoff` (ZephCore `backoff.multiplier`, retired in 1.18.3): kept, sanitised and
    /// saved for the round trip; not used.
    pub backoff_multiplier: f32,
    /// `gps.ffix` (ZephCore 1.18.3 `gps firstfix`): the first-fix timeout in seconds, -1 for
    /// the build default. Kept and saved so a ZephCore file survives a round trip; this port's
    /// GPS manager does not use it.
    pub gps_first_fix: i32,
    /// `gps.fence` (ZephCore 1.18.3's GPS guard, `gps fence`): the fence radius around the
    /// configured position in metres, 0 = off, -1 = the build default (1000 m).
    pub gps_fence: i32,
    /// `gps.guard` (`gps guard on|off`): 1 = the GPS guard checks fixes and GPS time.
    pub gps_guard: u8,
    /// `zc.cad_ceil` (`cad.ceiling`), 5-59 s, default 15: how long listen-before-talk may hold a
    /// packet back, from its first refusal, before it is sent without the channel check.
    pub cad_ceiling: u8,
    /// `zc.twin` (ZephCore `twin.guard`), default 1: the repeater does not forward a damaged copy
    /// of a flood it forwarded (see [`crate::ext::twin_guard`]).
    pub twin_guard: u8,
    /// `zc.fwd_filter` (ZephCore 1.19.1 `filter on|off`), default 1: the repeater refuses flood
    /// requests of dead pairs (see [`crate::ext::dead_pair`]). Off keeps learning. Any non-zero
    /// value is on (ZephCore's `saneBool` maps junk to 1), so it is not sanitised on load.
    pub fwd_filter: u8,
    /// `zc.fwd_sweep` (ZephCore 1.19.2 `filter sweepers on|off`), default 1: the repeater also
    /// holds requesters that many targets leave unanswered. Read like `fwd_filter`.
    pub fwd_sweep: u8,
    /// `zc.rad` and `zc.rad_int` (ZephCore 1.19.1 `set rad` and `set rad duty`, the Radiacode
    /// reads): kept and saved for the round trip, like `cad_ceiling`; not used, EmberMesh has no
    /// Radiacode support. Defaults off and [`RC_DUTY_DEFAULT_SEC`].
    pub rad_on: u8,
    pub rad_duty: u32,
    /// `zc.lowbatt` (ZephCore 1.19.2 `set lowbatt on|off`), default 0: the low-battery mode of the
    /// server roles (see [`crate::ext::low_batt`]).
    pub lowbatt_on: u8,
    /// `zc.lb_eco`, `zc.lb_sleep` and `zc.lb_resume` (`set lowbatt.mv`), mV per cell: read them
    /// together with [`lowbatt_limits`](Self::lowbatt_limits).
    pub lowbatt_eco_mv: u16,
    pub lowbatt_sleep_mv: u16,
    pub lowbatt_resume_mv: u16,
    /// `zc.eco` (`set eco on|off`), default 0: eco by hand; the node clears it when the battery
    /// has recovered.
    pub eco_on: u8,
    /// `zc.req_lim` (this port's `filter rate on|off`), default 1: the repeater refuses flood
    /// requests of a class that sends too many (see [`crate::ext::req_limit`]).
    pub req_limit: u8,
    /// `comp.ble_name` (ZephCore 1.18.3 `set ble.name`), "" for the default. Kept and saved for
    /// the round trip; the Bluetooth name follows the node name here.
    pub ble_name: [u8; 32],
    pub sf: u8,
    pub cr: u8,
    pub allow_read_only: u8,
    pub multi_acks: u8,
    pub bw: f32,
    pub flood_max: u8,
    pub flood_max_unscoped: u8,
    pub flood_max_advert: u8,
    pub interference_threshold: u8,
    pub leds_disabled: u8,
    pub leds_radio_mode: u8,
    pub leds_hb_mode: u8,
    pub led_brightness: u8,
    pub powersaving_enabled: u8,
    pub powersaving_set: u8,
    pub gps_enabled: u8,
    pub gps_enabled_set: u8,
    pub gps_interval: u32,
    /// `gps.period` (MeshCore 1.19 `gps period`), seconds as set, 0 = continuous. Only meaningful
    /// while [`gps_period_set`](Self::gps_period_set) is non-zero: otherwise the period is
    /// [`gps_interval`](Self::gps_interval), which is what drives the receiver (the period
    /// clamped). Read it with [`gps_period_secs`](Self::gps_period_secs), set it with
    /// [`set_gps_period`](Self::set_gps_period). Saved as `gps.period` only while it is set, so a
    /// file that never set a period the interval cannot hold is ZephCore's byte for byte.
    pub gps_period: u32,
    /// `gps_period` holds a period that is not `gps_interval`.
    pub gps_period_set: u8,
    pub gps_standby_max: u32,
    pub advert_loc_policy: u8,
    pub discovery_mod_timestamp: u32,
    pub adc_multiplier: f32,
    pub owner_info: [u8; 120],
    pub rx_boost: u8,
    pub fem_rxgain: u8,
    pub rx_duty_cycle: u8,
    pub meshtimesync: u8,
    pub cad_auto: u8,
    pub cad_offset: i8,
    pub probe_interval: u8,
    pub cad_busycap: u8,
    pub extra_sf: [u8; EXTRA_SF_MAX],
    pub display_rotate: u8,
    pub input_rotate: u8,
    pub tz_offset: f32,
    pub cad_base: u8,
    pub manual_add_contacts: u8,
    pub telemetry_mode_base: u8,
    pub telemetry_mode_loc: u8,
    pub telemetry_mode_env: u8,
    pub ble_pin: u32,
    pub buzzer_quiet: u8,
    pub autoadd_config: u8,
    pub client_repeat: u8,
    pub offgrid_home_freq: f32,
    pub path_hash_mode: u8,
    pub autoadd_max_hops: u8,
    pub loop_detect: u8,
    pub default_scope_name: [u8; 31],
    pub default_scope_key: [u8; 16],
    pub ble_disabled: u8,
    pub display_brightness: u8,
    pub wake_on_msg: u8,
    pub msg_light: u8,
    pub screen_off_secs: u16,
    pub auto_shutdown_mv: u16,
    pub auto_shutdown_set: u8,
    pub v_contact_enabled: u8,
    pub v_battery_alert_mv: u16,
    pub v_contact_flags: u8,
    pub wifi_ssid: [u8; 33],
    pub wifi_pwd: [u8; 64],
    pub wifi_enabled: u8,
    /// This port's own pref (no ZephCore field): the ESP32-S3 OTA hotspot is open (0) or WPA2
    /// with a fresh random key per `start ota` (1). Servers only; `prefs.json` key `zc.ota_ap`,
    /// written only while it is 1.
    pub ota_ap: u8,
    /// Flood retry: resends of a transmitted flood that no neighbour echoed (0 off, at most
    /// `FLOOD_RETRY_MAX`). Role default: companion 1, servers 0. `prefs.json` key `zc.f_retry`,
    /// written only when it differs from the role default.
    pub flood_retry: u8,
    /// Wait before a flood retry, in ms (0 = auto, else 500..=30000). `zc.f_retry_w`.
    pub flood_retry_wait: u16,
    /// Servers: minimum minutes between adverts from one source key (0 off, at most 1440).
    /// `zc.f_adv_gap`.
    pub flood_advert_gap: u16,
    /// Servers: floods accepted per minute from one source key (0 off). `zc.f_rate`.
    pub flood_rate: u8,
    /// `bridge.enabled` (upstream `bridge_enabled`), default 1. Bridge images use it; the others carry
    /// it only as far as `prefs.json` is concerned (see [`json::ServerJson`]).
    pub bridge_enabled: u8,
    /// `bridge.delay` (upstream `bridge_delay`): ms before a bridged packet enters the mesh,
    /// 0-10000, default 500.
    pub bridge_delay: u16,
    /// `bridge.source` (upstream `bridge_pkt_src`): 0 sends from `log_tx`, 1 from `log_rx`.
    pub bridge_pkt_src: u8,
    /// `bridge.baud` (upstream `bridge_baud`): 9600-115200, default 115200.
    pub bridge_baud: u32,
    /// `bridge.channel` (upstream `bridge_channel`): ESP-NOW channel, 0-14, default 1.
    pub bridge_channel: u8,
    /// `bridge.secret` (upstream `bridge_secret`): the ESP-NOW XOR key, at most 15 characters and
    /// NUL-terminated, default `LVSITANOS`.
    pub bridge_secret: [u8; 16],
    /// Damaged-packet recovery (companion only): bit [`DMG_ON`] keeps frames whose payload CRC
    /// failed, bit [`DMG_ALL`] also tries every known key. Other bits are cleared on load.
    /// This port's own key `zc.dmg`, written only while it is not 0.
    pub dmg: u8,
    /// Companion WiFi: an app over TCP (no authentication) may export the private key. 0 off
    /// (the default), 1 on. This port's own key `zc.wifi_kx`, written only while it is 1.
    pub wifi_key_export: u8,
    /// Contact overflow (companion with a card, on-device UI builds): a full contact table
    /// moves its oldest contact to the card instead of dropping it, and an advert brings a card
    /// contact back. 0 off (the default), 1 on. This port's own key `zc.ovf`, written only
    /// while it is 1.
    #[cfg(any(test, feature = "ui-tap"))]
    pub contact_overflow: u8,
    /// The named time zone the on-device screen shows times in (on-device UI builds): an id of
    /// the screen's zone list, 0 for none, which is the manual offset `tz_offset`. A node
    /// without a screen never reads it. This port's own key `zc.tzn`, written only while it is
    /// not 0; `set tz.offset` sets it back to 0, so the offset the phone app sets applies.
    #[cfg(any(test, feature = "ui-tap"))]
    pub tz_zone: u8,
    /// The PA fan's mode on a board with one (the LilyGo T-Beam 1W): [`FAN_MODE_AUTO`] (the
    /// default), [`FAN_MODE_ON`] or [`FAN_MODE_OFF`]. Any other value loads as auto. A board
    /// without a fan never reads it. This port's own key `zc.fan`, written only while it is not
    /// auto (MeshCore keeps the same setting in its own settings store as `fan`).
    pub fan_mode: u8,
    /// The fan's thermal hysteresis: off below this PA temperature, °C, 0 to [`FAN_LO_MAX_C`],
    /// below [`fan_hi`](Self::fan_hi); default [`FAN_LO_DEFAULT_C`]. This port's own key
    /// `zc.fan_lo`, written only while it is not the default.
    pub fan_lo: u8,
    /// The fan's thermal hysteresis: on at or above this PA temperature, °C, above
    /// [`fan_lo`](Self::fan_lo) and at most [`FAN_HI_MAX_C`]; default [`FAN_HI_DEFAULT_C`]. This
    /// port's own key `zc.fan_hi`, written only while it is not the default.
    pub fan_hi: u8,
}

/// [`NodePrefs::fan_mode`]: the fan follows the PA temperature (and warm transmissions).
pub const FAN_MODE_AUTO: u8 = 0;
/// [`NodePrefs::fan_mode`]: the fan always runs.
pub const FAN_MODE_ON: u8 = 1;
/// [`NodePrefs::fan_mode`]: the fan never runs.
pub const FAN_MODE_OFF: u8 = 2;
/// Default [`NodePrefs::fan_lo`], °C (MeshCore's T-Beam 1W `FAN_DEFAULT_LO_C`).
pub const FAN_LO_DEFAULT_C: u8 = 30;
/// Default [`NodePrefs::fan_hi`], °C (MeshCore's T-Beam 1W `FAN_DEFAULT_HI_C`).
pub const FAN_HI_DEFAULT_C: u8 = 36;
/// Highest [`NodePrefs::fan_lo`], °C (MeshCore's `set fan.lo` bound).
pub const FAN_LO_MAX_C: u8 = 100;
/// Highest [`NodePrefs::fan_hi`], °C (MeshCore's `set fan.hi` bound).
pub const FAN_HI_MAX_C: u8 = 120;

/// Whether `lo`..`hi` is a valid fan hysteresis: `lo` at most [`FAN_LO_MAX_C`], `hi` above `lo`
/// and at most [`FAN_HI_MAX_C`].
pub const fn fan_thresholds_valid(lo: u8, hi: u8) -> bool {
    lo <= FAN_LO_MAX_C && hi > lo && hi <= FAN_HI_MAX_C
}

/// Bit 0 of [`NodePrefs::dmg`]: damaged-packet recovery is on.
pub const DMG_ON: u8 = 1;
/// Bit 1 of [`NodePrefs::dmg`]: also try keys whose 1-byte hash does not match.
pub const DMG_ALL: u8 = 2;

/// Upper bound of [`NodePrefs::flood_retry`].
pub const FLOOD_RETRY_MAX: u8 = 3;
/// Lower bound of a non-zero [`NodePrefs::flood_retry_wait`], in ms.
pub const FLOOD_RETRY_WAIT_MIN_MS: u16 = 500;
/// Upper bound of a non-zero [`NodePrefs::flood_retry_wait`], in ms.
pub const FLOOD_RETRY_WAIT_MAX_MS: u16 = 30_000;
/// Upper bound of [`NodePrefs::flood_advert_gap`], in minutes.
pub const FLOOD_ADVERT_GAP_MAX_MIN: u16 = 1440;
/// The companion's default [`NodePrefs::flood_retry`].
pub const FLOOD_RETRY_COMPANION: u8 = 1;

/// Upstream's bridge defaults (`CommonCLI` `NodePrefs` and `initNodePrefs`).
pub const BRIDGE_DEFAULT_DELAY_MS: u16 = 500;
/// Upstream's default bridge baud rate.
pub const BRIDGE_DEFAULT_BAUD: u32 = 115_200;
/// Upstream's default bridge ESP-NOW channel.
pub const BRIDGE_DEFAULT_CHANNEL: u8 = 1;
/// Upstream's default bridge secret.
pub const BRIDGE_DEFAULT_SECRET: &str = "LVSITANOS";

/// `strcpy` into a zeroed fixed buffer, truncating so the terminator always fits.
pub fn set_cstr(dst: &mut [u8], s: &str) {
    dst.fill(0);
    let n = s.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&s.as_bytes()[..n]);
}

/// The text of a NUL-terminated buffer, up to the first NUL (or the whole buffer).
pub fn cstr_bytes(buf: &[u8]) -> &[u8] {
    buf.split(|&b| b == 0).next().unwrap_or_default()
}

impl Default for NodePrefs {
    fn default() -> Self {
        Self::new(&BuildDefaults::default())
    }
}

/// Nearest quarter hour; 0 (UTC) for NaN or a value outside -12..=14 (`tz_offset_sanitize`).
pub fn tz_offset_sanitize(hours: f32) -> f32 {
    if hours.is_nan() || !(-12.0..=14.0).contains(&hours) {
        return 0.0;
    }
    let q = hours * 4.0;
    // |q| <= 56, so the truncating cast is exact; C does the same.
    (if q < 0.0 { q - 0.5 } else { q + 0.5 }) as i32 as f32 * 0.25
}

/// `tz_offset_minutes`: whole minutes from a sanitised value.
pub fn tz_offset_minutes(hours: f32) -> i16 {
    let m = tz_offset_sanitize(hours) * 60.0;
    (if m < 0.0 { m - 0.5 } else { m + 0.5 }) as i16
}

fn sane_float32(v: f32, lo: f32, hi: f32, fallback: f32) -> f32 {
    if v.is_nan() || v < lo || v > hi {
        fallback
    } else {
        v
    }
}

fn sane_float64(v: f64, lo: f64, hi: f64, fallback: f64) -> f64 {
    if v.is_nan() || v < lo || v > hi {
        fallback
    } else {
        v
    }
}

pub(crate) fn sane_bool(v: u8, fallback: u8) -> u8 {
    if v <= 1 { v } else { fallback }
}

fn sane_enum(v: u8, max: u8) -> u8 {
    if v <= max { v } else { 0 }
}

/// The `gps_period` a loader starts from: still this afterwards means the file had no `gps.period`.
pub(crate) const GPS_PERIOD_NOT_IN_FILE: u32 = u32::MAX;

/// `BLE_NAME_PREFIX`: what the Bluetooth name starts with when no `ble.name` is set.
pub const BLE_NAME_PREFIX: &str = "MeshCore-";

/// `clampGpsInterval`: 0 = always on, else 10 s to one week.
pub fn clamp_gps_interval(sec: u32) -> u32 {
    if sec == 0 {
        0
    } else {
        sec.clamp(GPS_INTERVAL_MIN_SEC, GPS_INTERVAL_MAX_SEC)
    }
}

/// The radio plausibility test (ZephCore `saneRadio`): a preset some radio could run. The
/// bandwidth must be a LoRa bandwidth of the build's radio ([`radio_bw_valid`]). A NaN frequency
/// or bandwidth is out of range; ZephCore lets a NaN frequency pass. Whether this build's radio
/// has the frequency is [`NodePrefs::radio_implausible`]'s further test.
pub fn radio_out_of_range(freq: f32, sf: u8, bw: f32, build: &BuildDefaults) -> bool {
    !(RADIO_FREQ_MIN_MHZ..=RADIO_FREQ_MAX_MHZ).contains(&freq)
        || !(5..=12).contains(&sf)
        || !radio_bw_valid(bw, build.bw_max_khz, build.radio_kind)
}

impl NodePrefs {
    /// Every field zero, as a blank role holds before boot. Not a valid
    /// configuration (the radio preset is 0 MHz): the role's boot loads the real prefs.
    pub const BLANK: Self = Self {
        airtime_factor: 0.0,
        node_name: [0; 32],
        node_lat: 0.0,
        node_lon: 0.0,
        password: [0; 16],
        freq: 0.0,
        tx_power_dbm: 0,
        disable_fwd: 0,
        advert_interval: 0,
        flood_advert_interval: 0,
        rx_delay_base: 0.0,
        tx_delay_factor: 0.0,
        guest_password: [0; 16],
        ro_password: [0; 16],
        direct_tx_delay_factor: 0.0,
        backoff_multiplier: 0.0,
        gps_first_fix: 0,
        gps_fence: 0,
        gps_guard: 0,
        cad_ceiling: 0,
        twin_guard: 0,
        fwd_filter: 0,
        fwd_sweep: 0,
        rad_on: 0,
        rad_duty: 0,
        lowbatt_on: 0,
        lowbatt_eco_mv: 0,
        lowbatt_sleep_mv: 0,
        lowbatt_resume_mv: 0,
        eco_on: 0,
        req_limit: 0,
        ble_name: [0; 32],
        sf: 0,
        cr: 0,
        allow_read_only: 0,
        multi_acks: 0,
        bw: 0.0,
        flood_max: 0,
        flood_max_unscoped: 0,
        flood_max_advert: 0,
        interference_threshold: 0,
        leds_disabled: 0,
        leds_radio_mode: 0,
        leds_hb_mode: 0,
        led_brightness: 0,
        powersaving_enabled: 0,
        powersaving_set: 0,
        gps_enabled: 0,
        gps_enabled_set: 0,
        gps_interval: 0,
        gps_period: 0,
        gps_period_set: 0,
        gps_standby_max: 0,
        advert_loc_policy: 0,
        discovery_mod_timestamp: 0,
        adc_multiplier: 0.0,
        owner_info: [0; 120],
        rx_boost: 0,
        fem_rxgain: 0,
        rx_duty_cycle: 0,
        meshtimesync: 0,
        cad_auto: 0,
        cad_offset: 0,
        probe_interval: 0,
        cad_busycap: 0,
        extra_sf: [0; EXTRA_SF_MAX],
        display_rotate: 0,
        input_rotate: 0,
        tz_offset: 0.0,
        cad_base: 0,
        manual_add_contacts: 0,
        telemetry_mode_base: 0,
        telemetry_mode_loc: 0,
        telemetry_mode_env: 0,
        ble_pin: 0,
        buzzer_quiet: 0,
        autoadd_config: 0,
        client_repeat: 0,
        offgrid_home_freq: 0.0,
        path_hash_mode: 0,
        autoadd_max_hops: 0,
        loop_detect: 0,
        default_scope_name: [0; 31],
        default_scope_key: [0; 16],
        ble_disabled: 0,
        display_brightness: 0,
        wake_on_msg: 0,
        msg_light: 0,
        screen_off_secs: 0,
        auto_shutdown_mv: 0,
        auto_shutdown_set: 0,
        v_contact_enabled: 0,
        v_battery_alert_mv: 0,
        v_contact_flags: 0,
        wifi_ssid: [0; 33],
        wifi_pwd: [0; 64],
        wifi_enabled: 0,
        ota_ap: 0,
        flood_retry: 0,
        flood_retry_wait: 0,
        flood_advert_gap: 0,
        flood_rate: 0,
        bridge_enabled: 0,
        bridge_delay: 0,
        bridge_pkt_src: 0,
        bridge_baud: 0,
        bridge_channel: 0,
        bridge_secret: [0; 16],
        dmg: 0,
        wifi_key_export: 0,
        #[cfg(any(test, feature = "ui-tap"))]
        contact_overflow: 0,
        #[cfg(any(test, feature = "ui-tap"))]
        tz_zone: 0,
        fan_mode: 0,
        fan_lo: 0,
        fan_hi: 0,
    };

    /// The limits of the low-battery mode.
    pub const fn lowbatt_limits(&self) -> Limits {
        Limits {
            eco: self.lowbatt_eco_mv,
            sleep: self.lowbatt_sleep_mv,
            resume: self.lowbatt_resume_mv,
        }
    }

    /// Stores the limits of the low-battery mode.
    pub const fn set_lowbatt_limits(&mut self, l: Limits) {
        self.lowbatt_eco_mv = l.eco;
        self.lowbatt_sleep_mv = l.sleep;
        self.lowbatt_resume_mv = l.resume;
    }

    /// `initNodePrefs()`: every field at ZephCore's default for `build`.
    pub fn new(build: &BuildDefaults) -> Self {
        let mut p = Self {
            airtime_factor: 9.0,
            node_name: [0; 32],
            node_lat: 0.0,
            node_lon: 0.0,
            password: [0; 16],
            freq: DEFAULT_FREQ_MHZ,
            tx_power_dbm: build.tx_power_dbm,
            disable_fwd: 0,
            advert_interval: 0,
            flood_advert_interval: 47,
            rx_delay_base: 0.0,
            tx_delay_factor: 0.5,
            guest_password: [0; 16],
            ro_password: [0; 16],
            direct_tx_delay_factor: 0.3,
            backoff_multiplier: 0.2,
            gps_first_fix: -1,
            gps_fence: -1,
            gps_guard: 1,
            cad_ceiling: CAD_CEILING_DEFAULT_S,
            twin_guard: 1,
            fwd_filter: 1,
            fwd_sweep: 1,
            rad_on: 0,
            rad_duty: RC_DUTY_DEFAULT_SEC,
            lowbatt_on: 0,
            lowbatt_eco_mv: Limits::DEFAULT.eco,
            lowbatt_sleep_mv: Limits::DEFAULT.sleep,
            lowbatt_resume_mv: Limits::DEFAULT.resume,
            eco_on: 0,
            req_limit: 1,
            ble_name: [0; 32],
            sf: DEFAULT_SPREADING_FACTOR,
            cr: DEFAULT_CODING_RATE,
            allow_read_only: 0,
            multi_acks: 0,
            bw: DEFAULT_BANDWIDTH_KHZ,
            flood_max: 64,
            flood_max_unscoped: 64,
            flood_max_advert: 8,
            interference_threshold: 0,
            leds_disabled: 0,
            leds_radio_mode: 0,
            leds_hb_mode: 0,
            led_brightness: 100,
            powersaving_enabled: build.powersaving_default,
            powersaving_set: 1,
            gps_enabled: 0,
            gps_enabled_set: 0,
            gps_interval: 300,
            gps_period: 0,
            gps_period_set: 0,
            gps_standby_max: GPS_STANDBY_MAX_DEFAULT_SEC,
            advert_loc_policy: ADVERT_LOC_NONE,
            discovery_mod_timestamp: 0,
            adc_multiplier: 0.0,
            owner_info: [0; 120],
            rx_boost: build.rx_boost_default,
            fem_rxgain: 1,
            rx_duty_cycle: 0,
            meshtimesync: 0,
            cad_auto: 1,
            cad_offset: 0,
            probe_interval: 15,
            cad_busycap: 15,
            extra_sf: [0; EXTRA_SF_MAX],
            display_rotate: 0,
            input_rotate: 0,
            tz_offset: 0.0,
            cad_base: 0,
            manual_add_contacts: 0,
            telemetry_mode_base: 0,
            telemetry_mode_loc: 0,
            telemetry_mode_env: 0,
            ble_pin: 0,
            buzzer_quiet: 0,
            autoadd_config: 0,
            client_repeat: 0,
            offgrid_home_freq: 0.0,
            path_hash_mode: 1,
            autoadd_max_hops: 0,
            loop_detect: 0,
            default_scope_name: [0; 31],
            default_scope_key: [0; 16],
            ble_disabled: 0,
            display_brightness: 0,
            wake_on_msg: 1,
            msg_light: 0,
            screen_off_secs: 0,
            auto_shutdown_mv: build.auto_shutdown_mv,
            auto_shutdown_set: u8::from(build.auto_shutdown_mv > 0),
            v_contact_enabled: 1,
            v_battery_alert_mv: BATTERY_ALERT_BOARD_DEFAULT,
            v_contact_flags: 0,
            wifi_ssid: [0; 33],
            wifi_pwd: [0; 64],
            wifi_enabled: 1,
            ota_ap: 0,
            flood_retry: 0,
            flood_retry_wait: 0,
            flood_advert_gap: 0,
            flood_rate: 0,
            bridge_enabled: 1,
            bridge_delay: BRIDGE_DEFAULT_DELAY_MS,
            bridge_pkt_src: 0,
            bridge_baud: BRIDGE_DEFAULT_BAUD,
            bridge_channel: BRIDGE_DEFAULT_CHANNEL,
            bridge_secret: [0; 16],
            dmg: 0,
            wifi_key_export: 0,
            #[cfg(any(test, feature = "ui-tap"))]
            contact_overflow: 0,
            #[cfg(any(test, feature = "ui-tap"))]
            tz_zone: 0,
            fan_mode: FAN_MODE_AUTO,
            fan_lo: FAN_LO_DEFAULT_C,
            fan_hi: FAN_HI_DEFAULT_C,
        };
        set_cstr(&mut p.password, build.admin_password);
        set_cstr(&mut p.guest_password, build.guest_password);
        set_cstr(&mut p.bridge_secret, BRIDGE_DEFAULT_SECRET);
        p
    }

    /// The GPS period in seconds, 0 = continuous.
    pub fn gps_period_secs(&self) -> u32 {
        if self.gps_period_set == 0 {
            self.gps_interval
        } else {
            self.gps_period
        }
    }

    /// Sets the GPS period as `gps period` does: `gps_interval`, which the receiver runs with, is
    /// it clamped (0 = continuous, else 10 s to a week); `gps_period` keeps it only if clamping
    /// changed it.
    pub fn set_gps_period(&mut self, secs: u32) {
        self.gps_interval = clamp_gps_interval(secs);
        let differs = self.gps_interval != secs;
        self.gps_period = if differs { secs } else { 0 };
        self.gps_period_set = u8::from(differs);
    }

    /// After a `prefs.json` load that started from [`GPS_PERIOD_NOT_IN_FILE`]: a `gps.period` in
    /// the file runs the receiver (MeshCore 1.19's file); without one it is `gps.int`
    /// (ZephCore's).
    pub(crate) fn settle_gps_period(&mut self) {
        if self.gps_period == GPS_PERIOD_NOT_IN_FILE {
            self.gps_period = 0;
            self.gps_period_set = 0;
        } else {
            self.set_gps_period(self.gps_period);
        }
    }

    /// Companion defaults (`main_companion.cpp`: `initNodePrefs` plus the Kconfig GPS duty).
    pub fn companion(build: &BuildDefaults) -> Self {
        let mut p = Self::new(build);
        p.gps_interval = build.gps_poll_interval_sec;
        p.flood_retry = FLOOD_RETRY_COMPANION;
        p
    }

    /// Repeater defaults (`RepeaterMesh` constructor).
    pub fn repeater(build: &BuildDefaults) -> Self {
        let mut p = Self::new(build);
        set_cstr(&mut p.node_name, "Repeater");
        p.advert_loc_policy = ADVERT_LOC_PREFS;
        p.loop_detect = LOOP_DETECT_MODERATE;
        p.gps_interval = build.repeater_gps_interval_sec;
        p.gps_enabled = 1;
        p.gps_enabled_set = 1;
        p
    }

    /// Room server defaults (`RoomServerMesh` constructor).
    pub fn room(build: &BuildDefaults) -> Self {
        let mut p = Self::new(build);
        set_cstr(&mut p.node_name, "Room");
        p.advert_loc_policy = ADVERT_LOC_PREFS;
        p.disable_fwd = 1;
        p.gps_interval = build.repeater_gps_interval_sec;
        p.gps_enabled = 1;
        p.gps_enabled_set = 1;
        p
    }

    /// Sensor defaults: [`new`](Self::new) with the name `Sensor`, no
    /// forwarding, advert location from the prefs, no periodic flood advert (upstream) and GPS
    /// off.
    pub fn sensor(build: &BuildDefaults) -> Self {
        let mut p = Self::new(build);
        set_cstr(&mut p.node_name, "Sensor");
        p.disable_fwd = 1;
        p.advert_loc_policy = ADVERT_LOC_PREFS;
        // Upstream simple_sensor: a zero-hop advert every 2 minutes (`advert_interval = 1`), so
        // nearby nodes keep discovering the sensor; no flood adverts.
        p.advert_interval = 1;
        p.flood_advert_interval = 0;
        p.gps_enabled = 0;
        p
    }

    /// True when freq, sf or bw is outside the accepted radio ranges (`saneRadio`).
    pub fn radio_implausible(&self, build: &BuildDefaults) -> bool {
        radio_out_of_range(self.freq, self.sf, self.bw, build)
            || !radio_freq_valid(self.freq, build.radio_kind)
    }

    /// Replaces an implausible radio preset by the defaults (`saneRadio`), except the frequency
    /// of a node in off-grid mode.
    ///
    /// Returns true when the preset was replaced. The default preset is then not one the user
    /// chose, so the caller must keep transmit off (see [`crate::tx_guard`]). The coding rate
    /// does not count: [`sanitize`](Self::sanitize) clamps it, as ZephCore does.
    pub fn fix_radio(&mut self, build: &BuildDefaults) -> bool {
        let replace = self.radio_implausible(build);
        if replace {
            // An off-grid frequency stays: with any other one the repeat flag looks stale, and it
            // would be dropped with the remembered home frequency (by older firmware too).
            if !(offgrid_active(self) && radio_freq_valid(self.freq, build.radio_kind)) {
                self.freq = DEFAULT_FREQ_MHZ;
            }
            self.bw = DEFAULT_BANDWIDTH_KHZ;
            self.sf = DEFAULT_SPREADING_FACTOR;
            self.cr = DEFAULT_CODING_RATE;
            self.tx_power_dbm = build.tx_power_dbm;
        }
        replace
    }

    /// `auto_shutdown_upgrade`: a stored 3300 mV without the marker is the old default.
    pub fn auto_shutdown_upgrade(&mut self, build: &BuildDefaults) {
        if build.auto_shutdown_mv > 0
            && self.auto_shutdown_set == 0
            && self.auto_shutdown_mv == AUTO_SHUTDOWN_OLD_DEFAULT_MV
        {
            self.auto_shutdown_mv = build.auto_shutdown_mv;
        }
        self.auto_shutdown_set = 1;
    }

    /// `powersaving_upgrade`: a stored 0 without the marker takes the build default once.
    pub fn powersaving_upgrade(&mut self, build: &BuildDefaults) {
        if self.powersaving_set == 0 && self.powersaving_enabled == 0 {
            self.powersaving_enabled = build.powersaving_default;
        }
        self.powersaving_set = 1;
    }

    /// Upstream's `constrain` calls on the bridge fields after a load.
    fn sanitize_bridge(&mut self) {
        self.bridge_enabled = self.bridge_enabled.min(1);
        self.bridge_delay = self.bridge_delay.min(10_000);
        self.bridge_pkt_src = self.bridge_pkt_src.min(1);
        self.bridge_baud = self.bridge_baud.clamp(9600, 115_200);
        self.bridge_channel = self.bridge_channel.min(14);
        if let Some(last) = self.bridge_secret.last_mut() {
            *last = 0;
        }
    }

    /// `sanitizeNodePrefs`: range guards for prefs that came off flash.
    pub fn sanitize(&mut self, build: &BuildDefaults) {
        for s in [
            &mut self.node_name[..],
            &mut self.password,
            &mut self.guest_password,
            &mut self.ro_password,
            &mut self.owner_info,
            &mut self.default_scope_name,
            &mut self.wifi_ssid,
            &mut self.wifi_pwd,
        ] {
            if let Some(last) = s.last_mut() {
                *last = 0;
            }
        }
        self.wifi_enabled = sane_bool(self.wifi_enabled, 1);

        self.airtime_factor = sane_float32(
            self.airtime_factor,
            0.0,
            AIRTIME_FACTOR_MAX,
            AIRTIME_FACTOR_MAX,
        );
        self.rx_delay_base = sane_float32(self.rx_delay_base, 0.0, 3600.0, 0.0);
        self.adc_multiplier = sane_float32(self.adc_multiplier, 0.0, 30000.0, 0.0);
        // Turning off-grid repeat off retunes to it unasked, so it must be one the radio has.
        if !radio_freq_valid(self.offgrid_home_freq, build.radio_kind) {
            self.offgrid_home_freq = 0.0;
        }
        self.backoff_multiplier = sane_float32(self.backoff_multiplier, 0.0, 2.0, 0.2);
        self.node_lat = sane_float64(self.node_lat, -90.0, 90.0, 0.0);
        self.node_lon = sane_float64(self.node_lon, -180.0, 180.0, 0.0);

        self.cr = self.cr.clamp(5, 8);
        self.tx_power_dbm = self.tx_power_dbm.clamp(-9, 30);
        if let Some(max) = build.max_tx_power_dbm {
            self.tx_power_dbm = self.tx_power_dbm.min(max);
        }

        self.client_repeat = sane_bool(self.client_repeat, 0);
        self.manual_add_contacts = sane_bool(self.manual_add_contacts, 0);
        self.multi_acks = sane_bool(self.multi_acks, 0);
        self.buzzer_quiet = sane_bool(self.buzzer_quiet, 0);
        self.gps_enabled = sane_bool(self.gps_enabled, 0);
        self.gps_enabled_set = sane_bool(self.gps_enabled_set, 0);
        if !(-1..=86_400).contains(&self.gps_first_fix) {
            self.gps_first_fix = -1;
        }
        self.gps_guard = sane_bool(self.gps_guard, 1);
        // A match rather than `RangeInclusive::contains`, which a second call site here makes the
        // compiler keep as an out-of-line function in every image.
        const FENCE_MAX: i32 = crate::gps::guard::FENCE_MAX_M as i32;
        if !matches!(self.gps_fence, -1..=FENCE_MAX) {
            self.gps_fence = -1;
        }
        self.twin_guard = sane_bool(self.twin_guard, 1);
        self.rad_on = sane_bool(self.rad_on, 0);
        self.rad_duty = clamp_rad_duty(self.rad_duty);
        self.lowbatt_on = sane_bool(self.lowbatt_on, 0);
        self.eco_on = sane_bool(self.eco_on, 0);
        if !self.lowbatt_limits().valid() {
            self.set_lowbatt_limits(Limits::DEFAULT);
        }
        if !(CAD_CEILING_MIN_S..=CAD_CEILING_MAX_S).contains(&self.cad_ceiling) {
            self.cad_ceiling = CAD_CEILING_DEFAULT_S;
        }
        self.auto_shutdown_set = sane_bool(self.auto_shutdown_set, 0);
        self.rx_duty_cycle = sane_bool(self.rx_duty_cycle, 0);
        self.leds_disabled = sane_bool(self.leds_disabled, 0);
        self.leds_radio_mode = sane_enum(self.leds_radio_mode, LEDS_RADIO_MAX);
        self.leds_hb_mode = sane_enum(self.leds_hb_mode, LEDS_HB_MAX);
        self.led_brightness = self.led_brightness.min(100);
        self.meshtimesync = sane_bool(self.meshtimesync, 0);
        self.cad_auto = sane_bool(self.cad_auto, 1);
        self.allow_read_only = sane_bool(self.allow_read_only, 0);
        self.powersaving_enabled = sane_bool(self.powersaving_enabled, build.powersaving_default);
        self.powersaving_set = sane_bool(self.powersaving_set, 0);
        self.display_rotate = sane_bool(self.display_rotate, 0);
        self.input_rotate = sane_bool(self.input_rotate, 0);
        self.rx_boost = sane_bool(self.rx_boost, build.rx_boost_default);
        self.fem_rxgain = sane_bool(self.fem_rxgain, 1);
        self.wake_on_msg = sane_bool(self.wake_on_msg, 1);
        self.msg_light = sane_bool(self.msg_light, 0);
        self.ota_ap = sane_bool(self.ota_ap, 0);
        self.dmg &= DMG_ON | DMG_ALL;
        self.wifi_key_export = sane_bool(self.wifi_key_export, 0);
        if self.fan_mode > FAN_MODE_OFF {
            self.fan_mode = FAN_MODE_AUTO;
        }
        if !fan_thresholds_valid(self.fan_lo, self.fan_hi) {
            self.fan_lo = FAN_LO_DEFAULT_C;
            self.fan_hi = FAN_HI_DEFAULT_C;
        }
        #[cfg(any(test, feature = "ui-tap"))]
        {
            self.contact_overflow = sane_bool(self.contact_overflow, 0);
        }
        self.flood_retry = self.flood_retry.min(FLOOD_RETRY_MAX);
        if self.flood_retry_wait != 0
            && !(FLOOD_RETRY_WAIT_MIN_MS..=FLOOD_RETRY_WAIT_MAX_MS).contains(&self.flood_retry_wait)
        {
            self.flood_retry_wait = 0;
        }
        self.flood_advert_gap = self.flood_advert_gap.min(FLOOD_ADVERT_GAP_MAX_MIN);
        self.sanitize_bridge();
        self.v_contact_enabled = sane_bool(self.v_contact_enabled, 1);
        self.ble_disabled = sane_bool(self.ble_disabled, 0);

        if self.telemetry_mode_base > TELEM_MODE_ALLOW_ALL {
            self.telemetry_mode_base = 0;
        }
        if self.telemetry_mode_loc > TELEM_MODE_ALLOW_ALL {
            self.telemetry_mode_loc = 0;
        }
        if self.telemetry_mode_env > TELEM_MODE_ALLOW_ALL {
            self.telemetry_mode_env = 0;
        }
        if self.advert_loc_policy > ADVERT_LOC_PREFS {
            self.advert_loc_policy = ADVERT_LOC_NONE;
        }

        if self.loop_detect > LOOP_DETECT_STRICT {
            self.loop_detect = LOOP_DETECT_MINIMAL;
        }
        if self.path_hash_mode > 2 {
            self.path_hash_mode = 1;
        }
        self.autoadd_max_hops = self.autoadd_max_hops.min(64);
        self.flood_max = self.flood_max.min(64);
        self.flood_max_unscoped = self.flood_max_unscoped.min(64);
        self.flood_max_advert = self.flood_max_advert.min(64);
        self.cad_busycap = self.cad_busycap.min(90);
        if !(CAD_OFFSET_MIN..=CAD_OFFSET_MAX).contains(&self.cad_offset) {
            self.cad_offset = 0;
        }
        // Only the range: a value set from the companion (`5.3`) is kept as given, and the
        // clock rounds it to the quarter hour (`tz_offset_minutes`).
        if self.tz_offset.is_nan() || !(-12.0..=14.0).contains(&self.tz_offset) {
            self.tz_offset = 0.0;
        }
        if self.probe_interval != 0 && self.probe_interval < 10 {
            self.probe_interval = 10;
        }

        if self.ble_pin > 999_999 {
            self.ble_pin = 0;
        }
        self.gps_interval = clamp_gps_interval(self.gps_interval);
        self.gps_standby_max = self.gps_standby_max.min(GPS_INTERVAL_MAX_SEC);
        if self.display_brightness != 0 {
            self.display_brightness = self.display_brightness.clamp(10, 100);
        }
        if self.screen_off_secs != 0 {
            self.screen_off_secs = self.screen_off_secs.clamp(5, 300);
        }
        if self.auto_shutdown_mv != 0 && !(2900..=4200).contains(&self.auto_shutdown_mv) {
            self.auto_shutdown_mv = build.auto_shutdown_mv;
        }
    }
}

#[cfg(test)]
mod bw_tests {
    use super::*;

    /// UNIT-LORATIME-006: only LoRa bandwidths pass, with the per-radio floor.
    #[test]
    fn only_lora_bandwidths_are_valid() {
        for ok in [
            7.8, 7.81, 10.4, 15.6, 20.8, 31.25, 41.7, 62.5, 125.0, 250.0, 500.0,
        ] {
            assert!(radio_bw_valid(ok, 500.0, RadioKind::Sx126x), "{ok}");
        }
        for bad in [
            0.0,
            -62.5,
            6.9,
            42.0,
            100.0,
            200.0,
            203.0,
            501.0,
            1000.0,
            f32::NAN,
        ] {
            assert!(!radio_bw_valid(bad, 500.0, RadioKind::Sx126x), "{bad}");
        }
        // The wide set needs the LR2021's set, not just a wider range.
        assert!(!radio_bw_valid(203.0, 1000.0, RadioKind::Sx126x));
        // LR2021: 31.25 kHz and up, plus the wide set.
        for ok in [
            31.25, 62.5, 125.0, 200.0, 203.0, 406.0, 500.0, 812.0, 1000.0,
        ] {
            assert!(radio_bw_valid(ok, 1000.0, RadioKind::Lr2021), "{ok}");
        }
        for bad in [7.8, 10.4, 20.8, 300.0, 1001.0] {
            assert!(!radio_bw_valid(bad, 1000.0, RadioKind::Lr2021), "{bad}");
        }
        // An LR2021 whose driver lacks the wide bandwidths (max 500) refuses them by range.
        assert!(!radio_bw_valid(812.0, 500.0, RadioKind::Lr2021));
    }

    #[test]
    fn the_lr1110_has_no_7_8_khz() {
        for bad in [7.0, 7.8, 7.81, 9.9, 203.0, 1000.0] {
            assert!(!radio_bw_valid(bad, 500.0, RadioKind::Lr1110), "{bad}");
        }
        for ok in [10.4, 15.6, 20.8, 31.25, 41.7, 62.5, 125.0, 250.0, 500.0] {
            assert!(radio_bw_valid(ok, 500.0, RadioKind::Lr1110), "{ok}");
        }
    }

    #[test]
    fn each_radio_has_its_own_frequency_ranges() {
        use RadioKind::{Lr1110, Lr2021, Sx126x};
        for radio in [Sx126x, Lr1110, Lr2021] {
            for ok in [150.0, 869.618, 960.0] {
                assert!(radio_freq_valid(ok, radio), "{radio:?} {ok}");
            }
            for bad in [149.99, 960.001, 1000.0, 1899.999, 2500.001, f32::NAN] {
                assert!(!radio_freq_valid(bad, radio), "{radio:?} {bad}");
            }
            for hf in [1900.0, 2400.0, 2500.0] {
                assert_eq!(radio_freq_valid(hf, radio), radio == Lr2021, "{radio:?}");
            }
        }
    }

    /// Turning off-grid repeat off retunes to the remembered home frequency without asking, so
    /// one the radio lacks is forgotten on load.
    #[test]
    fn a_home_frequency_the_radio_lacks_is_forgotten() {
        let b = BuildDefaults::default();
        for (home, kept) in [(915.0, 915.0), (1000.0, 0.0), (2400.0, 0.0)] {
            let mut p = NodePrefs::companion(&b);
            p.offgrid_home_freq = home;
            p.sanitize(&b);
            assert_eq!(p.offgrid_home_freq, kept, "{home}");
        }
    }

    #[test]
    fn a_replaced_preset_is_reported_on_every_radio() {
        for radio in [RadioKind::Sx126x, RadioKind::Lr1110] {
            let b = BuildDefaults {
                radio_kind: radio,
                ..BuildDefaults::default()
            };
            for (freq, sf, bw) in [
                (0.0, 8, 62.5),
                (5000.0, 8, 62.5),
                (f32::NAN, 8, 62.5),
                (f32::INFINITY, 8, 62.5),
                (f32::NEG_INFINITY, 8, 62.5),
                (915.0, 0, 62.5),
                (915.0, 13, 62.5),
                (915.0, 8, 100.0),
                (915.0, 8, f32::NAN),
            ] {
                let mut p = NodePrefs::companion(&b);
                (p.freq, p.sf, p.bw) = (freq, sf, bw);
                assert!(p.fix_radio(&b), "{radio:?} {freq} {sf} {bw}");
                assert_eq!(
                    (p.freq, p.sf, p.bw),
                    (
                        DEFAULT_FREQ_MHZ,
                        DEFAULT_SPREADING_FACTOR,
                        DEFAULT_BANDWIDTH_KHZ
                    )
                );
            }
            // The range's ends and a good preset are left alone.
            for freq in [RADIO_FREQ_MIN_MHZ, 915.0, 960.0] {
                let mut p = NodePrefs::companion(&b);
                p.freq = freq;
                assert!(!p.fix_radio(&b), "{radio:?} {freq}");
                assert_eq!(p.freq, freq);
            }
        }
        // 7.8 kHz is replaced only where the radio lacks it.
        let b = BuildDefaults::default();
        let mut p = NodePrefs::companion(&b);
        (p.freq, p.bw) = (915.0, 7.8);
        assert!(!p.fix_radio(&b));
        assert_eq!((p.freq, p.bw), (915.0, 7.8));
    }

    #[test]
    fn bandwidths_map_to_the_chip_values_by_whole_khz() {
        assert_eq!(lora_bw_hz(7.8), Some(7_812));
        assert_eq!(lora_bw_hz(41.7), Some(41_667));
        assert_eq!(lora_bw_hz(62.9), Some(62_500));
        assert_eq!(lora_bw_hz(200.0), Some(203_000));
        assert_eq!(lora_bw_hz(100.0), None);
        assert_eq!(lora_bw_hz(-1.0), None);
        assert_eq!(lora_bw_hz(f32::NAN), None);
    }

    #[test]
    fn the_loader_refuses_a_bandwidth_the_radio_lacks() {
        let b = BuildDefaults::default();
        assert!(!radio_out_of_range(869.5, 8, 62.5, &b));
        assert!(radio_out_of_range(869.5, 8, 100.0, &b));
        assert!(radio_out_of_range(869.5, 8, f32::NAN, &b));
    }
}

/// Boards whose build defaults differ: the B&Q Station G2 starts with the boosted RX gain off, and
/// its power cap (19 dBm) is below the 22 dBm another firmware may have stored.
#[cfg(test)]
mod board_default_tests {
    use super::golden::{companion_text, server_text};
    use super::*;

    fn g2() -> BuildDefaults {
        BuildDefaults {
            tx_power_dbm: 7,
            max_tx_power_dbm: Some(19),
            rx_boost_default: 0,
            ..BuildDefaults::default()
        }
    }

    #[test]
    fn the_rx_gain_of_a_fresh_node_follows_the_board() {
        for (build, want) in [(BuildDefaults::default(), 1), (g2(), 0)] {
            for p in [NodePrefs::companion(&build), NodePrefs::repeater(&build)] {
                assert_eq!(p.rx_boost, want);
            }
        }
    }

    #[test]
    fn a_stored_rx_gain_wins_over_the_board_default() {
        let b = g2();
        for stored in [0, 1] {
            let mut from = NodePrefs::companion(&b);
            from.rx_boost = stored;
            let mut p = NodePrefs::companion(&b);
            json::companion_from_json(&mut p, companion_text(&from).as_bytes(), &b).unwrap();
            assert_eq!(p.rx_boost, stored);
            let mut p = NodePrefs::repeater(&b);
            json::server_from_json(&mut p, server_text(&from).as_bytes(), &b).unwrap();
            assert_eq!(p.rx_boost, stored);
        }
    }

    #[test]
    fn a_file_without_the_key_or_with_garbage_gets_the_board_default() {
        for (b, want) in [(BuildDefaults::default(), 1), (g2(), 0)] {
            let mut p = NodePrefs::repeater(&b);
            json::server_from_json(&mut p, b"{}", &b).unwrap();
            assert_eq!(p.rx_boost, want);
            p.rx_boost = 7;
            p.sanitize(&b);
            assert_eq!(p.rx_boost, want);
            // An old binary file without the ZephCore extensions never held a choice.
            let mut p = NodePrefs::repeater(&b);
            legacy::server_decode(&mut p, &[0; 200], &b);
            assert_eq!(p.rx_boost, want);
        }
    }

    #[test]
    fn a_stored_power_above_the_cap_is_clamped() {
        let b = g2();
        assert_eq!(NodePrefs::companion(&b).tx_power_dbm, 7);
        let mut from = NodePrefs::companion(&b);
        for (stored, want) in [(22, 19), (20, 19), (19, 19), (7, 7), (-9, -9)] {
            from.tx_power_dbm = stored;
            let mut p = NodePrefs::companion(&b);
            json::companion_from_json(&mut p, companion_text(&from).as_bytes(), &b).unwrap();
            assert_eq!(p.tx_power_dbm, want);
            let mut p = NodePrefs::repeater(&b);
            json::server_from_json(&mut p, server_text(&from).as_bytes(), &b).unwrap();
            assert_eq!(p.tx_power_dbm, want);
        }
    }
}

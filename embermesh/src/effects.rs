//! What a role or the CLI asks the firmware to do once the current event is handled.
//!
//! Sync code never touches storage or resets the chip. It records the request here
//! and the async task that called it performs the request after the reply has been queued, so
//! the reply (and a delivery ack) leaves before a reboot or a flash write.

use core::ops::{BitOr, BitOrAssign};

/// Which stores the performer must write back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SaveMask(u16);

impl SaveMask {
    /// Nothing to write.
    pub const NONE: Self = Self(0);
    /// `prefs.json`.
    pub const PREFS: Self = Self(1);
    /// The contact list.
    pub const CONTACTS: Self = Self(1 << 1);
    /// The channel list.
    pub const CHANNELS: Self = Self(1 << 2);
    /// The client access list (server roles).
    pub const ACL: Self = Self(1 << 3);
    /// The identity file (a new private key is staged in the host).
    pub const IDENTITY: Self = Self(1 << 4);
    /// BLE bonds.
    pub const BONDS: Self = Self(1 << 5);
    /// The region map (server roles).
    pub const REGIONS: Self = Self(1 << 6);
    /// Queued `adv_blobs` slot writes (companion).
    pub const BLOBS: Self = Self(1 << 7);
    /// The uplink credentials and CA (observer).
    pub const UPLINK: Self = Self(1 << 8);
    /// The packet log file (repeater and room server): append the buffered lines, or erase it.
    pub const PKTLOG: Self = Self(1 << 9);
    /// The find-me allow list: write `/find_acl` (companion).
    pub const FIND: Self = Self(1 << 10);
    /// The crypto policy table: write `/crypto_pol` (companion, experimental `crypto-v2`
    /// feature only).
    pub const CRYPTO: Self = Self(1 << 11);
    /// The repeater's dead-pair table: write `/repeater/filter`.
    pub const FILTER: Self = Self(1 << 12);
    /// The state of the repeater's extension ([`crate::extension`]): run its staged commit.
    pub const EXT: Self = Self(1 << 13);

    /// Whether every bit of `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// The bits of both (`|` in a `const` context).
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether no bit is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The raw bits.
    pub const fn bits(self) -> u16 {
        self.0
    }
}

impl BitOr for SaveMask {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for SaveMask {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// The 7-byte public-key prefix that names an `adv_blobs` slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobKey(pub [u8; 7]);

/// How to restart. ZephCore defers every reset by 2 s so the reply can be transmitted first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebootKind {
    /// Plain reset (`reboot`, `clkreboot`, after `erase`).
    Normal,
    /// Into the chip's firmware-update mode (`start dfu`): the UF2 bootloader on nRF52, the ROM
    /// download mode on ESP32-S3.
    Bootloader,
    /// Into the BLE OTA DFU bootloader (`start ota` on nRF52).
    BleOta,
    /// Into WiFi OTA mode (`start ota` on ESP32): the reboot sets the retained OTA-mode flag.
    WifiOta,
}

/// A self-advertisement to send (`sendSelfAdvertisement(1500, flood)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdvertRequest {
    /// Flood-routed (`advert`) or zero-hop (`advert.zerohop`).
    pub flood: bool,
    /// Delay before the send, in milliseconds.
    pub delay_ms: u32,
}

/// A radio parameter set as data (frequency in MHz, bandwidth in kHz).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModemConfig {
    /// Frequency, MHz.
    pub freq_mhz: f32,
    /// Bandwidth, kHz.
    pub bw_khz: f32,
    /// Spreading factor.
    pub sf: u8,
    /// Coding rate denominator (5..=8).
    pub cr: u8,
}

/// Longest `tempradio` timeout, minutes (ZephCore `ZC_TEMPRADIO_MAX_MINS`). In milliseconds it
/// stays under half the wrapping 32-bit clock (2.1e9 < 2^31), so the revert deadline is sound.
pub const TEMPRADIO_MAX_MINS: u32 = 35_000;

/// A radio change the performer applies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RadioChange {
    /// `set tx`: the new TX power in dBm (the prefs already hold it).
    TxPower(i8),
    /// `tempradio`: run these parameters, applied after 2 s, restored after `timeout_mins`.
    Temporary {
        /// The temporary preset.
        config: ModemConfig,
        /// Minutes until the saved preset returns, 1 to [`TEMPRADIO_MAX_MINS`].
        timeout_mins: u32,
    },
    /// `set radio` / `set freq`: the prefs hold the new preset for the next boot, and the radio
    /// stays on `config` (the preset it runs now) until then.
    KeepRunning(ModemConfig),
}

/// Requests collected while one event or command is handled.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Effects {
    /// Stores to write back.
    pub save: SaveMask,
    /// Restart after the reply is out.
    pub reboot: Option<RebootKind>,
    /// Power the node off after the reply is out.
    pub power_off: bool,
    /// Power the node off because the battery is low (auto-shutdown): like `power_off`, but the
    /// shutdown reason is `Low Voltage` and the platform shows its low-battery screen.
    pub low_battery: bool,
    /// With `low_battery`: the app was told live (the companion's v-contact notice), so the
    /// `Low Voltage` reason is not saved for the next boot to report again.
    pub low_battery_quiet: bool,
    /// Restart to wait for the battery with the radio off (a server role's low-battery mode).
    pub hibernate: bool,
    /// Erase the whole file system and the BLE bonds (`erase`); `reboot` is also set.
    pub factory_reset: bool,
    /// Send a self-advertisement.
    pub advert: Option<AdvertRequest>,
    /// Broadcast a node discovery request (`discover.neighbors`).
    pub discover_neighbors: bool,
    /// A radio change.
    pub radio_reconfigure: Option<RadioChange>,
    /// The low-battery alert threshold changed: arm the alert again.
    pub rearm_battery_alert: bool,
    /// The auto-shutdown cutoff changed: restart the confirmation count.
    pub reset_shutdown_count: bool,
    /// Read this `adv_blobs` slot before the next step (driver-consumed; see
    /// [`crate::role::Persist::load_blob`]).
    pub blob_read: Option<BlobKey>,
    /// Stream the packet log to the console, then the held `log` reply (see
    /// [`crate::role::Persist::dump_log`]).
    pub dump_log: bool,
}

impl Effects {
    /// No requests.
    pub const NONE: Self = Self {
        save: SaveMask::NONE,
        reboot: None,
        power_off: false,
        low_battery: false,
        low_battery_quiet: false,
        hibernate: false,
        factory_reset: false,
        advert: None,
        discover_neighbors: false,
        radio_reconfigure: None,
        rearm_battery_alert: false,
        reset_shutdown_count: false,
        blob_read: None,
        dump_log: false,
    };

    /// Whether nothing is requested.
    pub fn is_none(&self) -> bool {
        *self == Self::NONE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_mask_ops() {
        let mut m = SaveMask::NONE;
        assert!(m.is_empty());
        m |= SaveMask::PREFS;
        m |= SaveMask::ACL;
        assert!(m.contains(SaveMask::PREFS) && m.contains(SaveMask::ACL));
        assert!(!m.contains(SaveMask::IDENTITY));
        assert!(m.contains(SaveMask::PREFS | SaveMask::ACL));
        assert_eq!(m.bits(), 0b1001);
        assert_eq!(SaveMask::BLOBS.bits(), 0x80);
        assert_eq!(SaveMask::UPLINK.bits(), 0x100);
        assert_eq!(SaveMask::EXT.bits(), 0x2000);
        assert!(!SaveMask::EXT.contains(SaveMask::FILTER));
        assert!(Effects::default().is_none());
    }
}

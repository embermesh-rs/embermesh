//! EmberMesh firmware for the ESP32-S3 boards (XIAO ESP32-S3 with the Wio-SX1262, RAK3112,
//! LilyGo T-Deck, T-Beam 1W and T-Beam Supreme, Heltec WiFi LoRa 32 V3, V4 and V4-R8, B&Q Station
//! G2).
//!
//! The chip layer lives in [`chip`], the board descriptions in [`board`] and [`boards`]; one
//! binary per board and role calls [`firmware!`]. Shared code branches on [`board::BoardSpec`]
//! capabilities and on [`RoleKind`].
//!
//! # Boot order
//!
//! The entry point of [`firmware!`] calls [`early_init`]: (1) the HAL, the reset reason and the
//! unclean-boot marker, the embedded PSRAM guard (`chip::efuse`: before any board pin is taken),
//! the board (rails and LEDs parked), the heap (the PSRAM first in the `psram` builds, then the
//! internal regions), the logger; then the esp-rtos scheduler and the thread executor, which runs
//! [`run`]: (2) the flash windows and the OTA boot check (a new image that keeps crashing is
//! reverted), then the fault console after repeated unclean boots, (3) the wired link
//! (USB-Serial-JTAG or UART0) and the watchdog (fed by the boot steps from here on), (4) the
//! entropy source and its confirmation, (5) the stores, then the early turn of an
//! extension if the role has one, (6) the radio, (7) the retained wall clock, (8) the role boot, (9) the radio service on its interrupt executor,
//! (10) BLE (companion), the OTA hotspot (companion, repeater, room server in their OTA mode,
//! feature `ota-ap`), the companion's WiFi station and TCP port after BLE (feature
//! `companion-wifi`, see [`net::wifi::companion_station_wanted`]) or the broker uplink on its
//! own thread (observer; repeater and room server with `uplink.enable on`; feature `wifi`; see
//! [`net_wanted`]), the T-Deck's on-demand WiFi handed to its manager, which starts nothing until
//! asked (feature `handheld-ota`, see [`handheld::wifi`]), (11) the board task (takes the
//! watchdog over, gated on the mesh loop; healthy-run mark) and the LED task, (12) the mesh loop.
//!
//! With feature `tdeck-ui` (the LilyGo T-Deck companion) the radio shares SPI2 with the display
//! (`chip::shared_spi`). The display task starts in step (6), as soon as the radio's build has
//! set up the shared bus: it waits until the peripheral rail has been up for
//! `tdeck::POWER_SETTLE_MS`, puts the microSD card into SPI mode (`tdeck::wake_card_once`) and
//! draws the boot splash; the boot waits for that first frame (at most
//! `tdeck::FIRST_FRAME_WAIT_MS`) before the role boots, so the splash is drawn at full speed. Step (9) waits the same way (the card is woken
//! once, by whichever comes first), and the input and storage tasks start right after the radio
//! service. The storage task reads its rollback counters (`/sd_ctr`) from the store at
//! step (5); the mesh loop writes them back (`Hooks::take_platform_file`).
//!
//! # OTA mode
//!
//! `start ota` on the companion and the plain repeater and room server replies with the
//! hotspot's address and reboots with the retained OTA request set. The next boot (only that one:
//! the request is taken at boot) skips BLE and starts the access point, its DHCP server and the
//! upload page instead (`net::softap`, `net::ota_http`); the mesh runs as usual. It ends with a
//! reboot to normal operation: after a good upload (into the new image), on `stop ota`, or after
//! `net::ota_http::IDLE_WINDOW_S` without activity. The hotspot never runs next to BLE; the
//! companion's WiFi station (feature `companion-wifi`) does, through esp-radio's coexistence,
//! and is off in the OTA mode. The uplink images (repeater and room server with
//! `wifi`) have no hotspot and no OTA mode: `start ota` opens the upload page on their WiFi
//! station, as on the observer.

#![no_std]
#![deny(unsafe_code)]

// Dependencies only some binaries reach (bringup_esp's logger, the BLE unit's crates).
use bt_hci as _;
use esp_println as _;
use esp_radio as _;
use esp_storage as _;
use meshcore as _;
use trouble_host as _;

pub mod board;
pub mod boards;
#[cfg(any(feature = "rs232-bridge", feature = "espnow-bridge"))]
pub mod bridge;
pub mod chip;
// The LilyGo T-Beam 1W's PA fan (feature `pa-fan`).
#[cfg(feature = "pa-fan")]
pub mod fan;
// The handheld's on-demand WiFi (the T-Deck).
#[cfg(feature = "handheld-ota")]
pub mod handheld;
#[cfg(feature = "low-battery")]
pub mod hibernate;
#[cfg(feature = "net")]
pub mod net;
// Automatic light sleep (feature `light-sleep`).
#[cfg(feature = "light-sleep")]
pub mod power;
pub mod pure;
// coex-spike: the throwaway BLE + WiFi coexistence spike.
#[cfg(feature = "coex-spike")]
pub mod spike;
#[cfg(feature = "tdeck-ui")]
pub mod tdeck;
// The T-Deck companion: no WiFi station of the uplink's or the XIAO companion's, no bridge, and
// no OTA hotspot (`ota-ap`): `handheld-ota` does not enable it.
#[cfg(all(
    feature = "tdeck-ui",
    any(
        feature = "ota-ap",
        feature = "wifi-station",
        feature = "companion-wifi",
        feature = "coex-spike",
        feature = "rs232-bridge",
        feature = "espnow-bridge"
    )
))]
compile_error!(
    "feature `tdeck-ui` does not go with `ota-ap`, `wifi`, `companion-wifi`, `coex-spike` or a bridge"
);
// `start ota` opens the live hotspot and replies with its key, so it must come only from a local
// link: the USB console or the app over Bluetooth. A mesh contact is refused by the CLI itself
// (`embermesh/handheld-cli`); the companion's TCP link has no authentication, so it is left out
// altogether (`tdeck-ui` excludes it as well).
#[cfg(all(feature = "handheld-hotspot", feature = "companion-wifi"))]
compile_error!("feature `handheld-hotspot` does not go with `companion-wifi`");
// coex-spike: the MbedTLS profile is chosen by exactly one feature (see Cargo.toml).
#[cfg(all(
    feature = "coex-spike",
    not(any(feature = "coex-spike-tls-full", feature = "coex-spike-tls-min"))
))]
compile_error!("coex-spike needs one of coex-spike-tls-full and coex-spike-tls-min");
#[cfg(all(feature = "coex-spike-tls-full", feature = "coex-spike-tls-min"))]
compile_error!("coex-spike-tls-full and coex-spike-tls-min do not go together");
// The bridges: one per image, and never with the WiFi station (the uplink, the observer): a
// station joined to an access point is held on its channel, which ESP-NOW would fight.
#[cfg(all(feature = "rs232-bridge", feature = "espnow-bridge"))]
compile_error!(
    "features `rs232-bridge` and `espnow-bridge` do not go together: one bridge per image"
);
#[cfg(all(feature = "rs232-bridge", feature = "wifi-station"))]
compile_error!(
    "feature `rs232-bridge` does not go with `wifi` (the bridge images carry no uplink)"
);
#[cfg(all(feature = "espnow-bridge", feature = "wifi-station"))]
compile_error!(
    "feature `espnow-bridge` does not go with `wifi`: the station's access point would set the channel"
);
// The companion's WiFi has its own station: not with the uplink's (`wifi`, which `coex-spike`
// includes) or a bridge.
#[cfg(all(
    feature = "companion-wifi",
    any(
        feature = "wifi-station",
        feature = "coex-spike",
        feature = "rs232-bridge",
        feature = "espnow-bridge"
    )
))]
compile_error!(
    "feature `companion-wifi` does not go with `wifi`, `coex-spike`, `rs232-bridge` or `espnow-bridge`"
);

use em_app::ble::{BleParams, BleShared, ble_params};
use em_app::clock::MIN_VALID_TIME;
use em_app::fault::{BANNER, FaultCmd, FaultConsole, panic_limit, should_enter_fault_console};
use em_app::link::UsbMode;
use em_app::log::{LogRing, default_level, level_policy};
use em_app::storage::device::FlashFault;
use em_app::storage::device::NoExt;
use em_app::{
    EmbassyMillis, MeshHooks, MeshIo, RadioCtlAdapter, RetainedSink, RngCell, boot_role,
    early_boot, install_port, run_mesh,
};
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_time::{Duration, Instant, Timer};
use embermesh::cli::{CliCaps, DfuSupport, PowerSaving, Role as CliRole};
use embermesh::clock::WallClock;
use embermesh::effects::RebootKind;
#[cfg(feature = "low-battery")]
use embermesh::ext::low_batt::was_hibernating;
use embermesh::extension::crash::Start;
use embermesh::link::CompanionLink;
use embermesh::prefs::{BuildDefaults, NodePrefs};
use embermesh::role::{BootCfg, BootInPlace, Halt, Persist, RoleInfo};
use esp_hal::gpio::Level;
use esp_hal::peripherals::BT;
use log::{error, info, warn};

use board::{BoardDef, BoardParts, BoardSpec, EspBoard, Parked};
use chip::boot::ResetInfo;
use chip::flash::LfsRegion;
use chip::radio::radio_task;
use chip::rng::EspEntropy;
use chip::wdt::Dog;
use chip::{ChipParts, boot, radio, retained, wdt, wired};
use pure::esp_reset::ESP32S3_LABELS;
use pure::panic_mark::PanicSource;
#[cfg(feature = "handheld-ota")]
use pure::platform_file::PlatformFile;
use pure::reset::{REASON_LEN, reset_reason_text_por};

pub use em_app::PortRadio;
pub use em_app::ble::BleLink;
pub use em_app::link::{MultiLink, USB, UsbConsole, UsbLink};
pub use em_app::uplink::StaticUplink;
pub use embermesh::link::NullLink;
pub use embermesh::role::{Driver, Role, RoleKind};
pub use embermesh::roles::companion::CompanionRole;
pub use embermesh::roles::kiss::KissRole;
pub use embermesh::roles::observer::ObserverRole;
pub use embermesh::roles::repeater::RepeaterRole;
pub use embermesh::roles::room::RoomServerRole;
pub use embermesh::roles::sensor::SensorRole;

/// The board the `tdeck-ui` images are for: their app descriptor names it
/// ([`TDECK_PROJECT_NAME`]), so only a T-Deck binary may be built with the feature (checked in
/// [`firmware!`]).
#[cfg(feature = "tdeck-ui")]
#[doc(hidden)]
pub const TDECK_BOARD_NAME: &str = embermesh::ota_image::BOARD_LILYGO_TDECK;

/// Whether `a` and `b` are the same string, at compile time (for the check above).
#[cfg(feature = "tdeck-ui")]
#[doc(hidden)]
pub const fn same_str(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Firmware version string reported by `ver`.
pub const FIRMWARE_VERSION: &str = embermesh::version::FIRMWARE_VERSION;

/// Build date in the `ver` format, for example `25 Nov 2026` (from `build.rs`).
pub const BUILD_DATE: &str = env!("EM_BUILD_DATE");

/// Build time in Unix seconds (`SOURCE_DATE_EPOCH`, else the build time; from `build.rs`).
pub const BUILD_EPOCH: u32 = parse_u32(env!("EM_BUILD_EPOCH"));

/// Parses a decimal `u32` at compile time.
const fn parse_u32(s: &str) -> u32 {
    let b = s.as_bytes();
    let mut i = 0;
    let mut v: u32 = 0;
    while i < b.len() {
        assert!(b[i].is_ascii_digit(), "EM_BUILD_EPOCH is not a number");
        v = v * 10 + (b[i] - b'0') as u32;
        i += 1;
    }
    v
}

/// The companion role of the ESP32-S3 binaries: 350 contacts, ZephCore's default.
pub type CompanionRoleT = CompanionRole<PortRadio>;
/// The repeater role. With feature `wifi` it carries the broker uplink (off until
/// `uplink.enable on` and a reboot).
#[cfg(feature = "wifi-station")]
pub type RepeaterRoleT = RepeaterRole<PortRadio, NodeUplink>;
/// The repeater role.
#[cfg(not(any(
    feature = "wifi-station",
    feature = "rs232-bridge",
    feature = "espnow-bridge"
)))]
pub type RepeaterRoleT = RepeaterRole<PortRadio>;
/// The repeater role with a bridge (features `rs232-bridge` and `espnow-bridge`, the
/// `repeater-bridge-*` images): the bridge runs over the transport task of [`bridge`].
#[cfg(any(feature = "rs232-bridge", feature = "espnow-bridge"))]
pub type RepeaterRoleT = RepeaterRole<
    PortRadio,
    embermesh::uplink::addon::NoUplink,
    embermesh::bridge::Bridge<BridgePortT>,
>;
/// The bridge port of a bridge image.
#[cfg(feature = "rs232-bridge")]
pub type BridgePortT = em_app::bridge::Rs232Port;
/// The bridge port of a bridge image.
#[cfg(feature = "espnow-bridge")]
pub type BridgePortT = em_app::bridge::EspNowPort;
/// The room server role. With feature `wifi` it carries the broker uplink, as the repeater.
#[cfg(feature = "wifi-station")]
pub type RoomServerRoleT = RoomServerRole<PortRadio, NodeUplink>;
/// The room server role.
#[cfg(not(feature = "wifi-station"))]
pub type RoomServerRoleT = RoomServerRole<PortRadio>;
/// The broker uplink of the repeater and room server (feature `wifi`).
#[cfg(feature = "wifi-station")]
pub type NodeUplink = embermesh::uplink::addon::UplinkAddon<StaticUplink>;
/// The sensor role.
pub type SensorRoleT = SensorRole<PortRadio>;
/// The KISS modem role.
pub type KissRoleT = KissRole<PortRadio>;
/// The observer role: receive only, every reception published over the WiFi/MQTT uplink.
pub type ObserverRoleT = ObserverRole<PortRadio, StaticUplink>;
/// The store: `/lfs` only (no external flash on these boards).
pub type Store = em_app::LfsStore<chip::flash::LfsRegion, em_app::storage::device::NoExt>;

/// The repeater role with the extension `X` (`embermesh::extension`), as
/// `firmware!(Board, Repeater, X, blank)` builds it.
pub type RepeaterExtRoleT<X> =
    RepeaterRole<PortRadio, embermesh::uplink::addon::NoUplink, embermesh::bridge::NoBridge, X>;

/// The blank of a repeater with an extension, for [`firmware!`]. `ext` is the extension's own
/// blank.
#[doc(hidden)]
pub const fn blank_repeater_ext<X: embermesh::extension::RepeaterExt>(
    ext: X,
) -> RepeaterExtRoleT<X> {
    const {
        assert!(
            !(X::PRESENT
                && cfg!(any(
                    feature = "wifi-station",
                    feature = "rs232-bridge",
                    feature = "espnow-bridge"
                ))),
            "a repeater with an extension cannot have an uplink or a bridge: build without \
             `wifi`, `rs232-bridge` and `espnow-bridge`"
        );
        assert!(
            !X::PRESENT
                || !cfg!(feature = "ota")
                || cfg!(feature = "unsigned-ota")
                || chip::ota::OTA_KEY.is_some()
                || chip::ota::OTA_FLAVOUR == embermesh::ota_image::FLAVOUR_BENCH,
            "this image would install unsigned updates from anyone in range: build with \
             EM_OTA_PUBKEY set to the public key of your update key (docs/ota.md), or turn on the \
             feature `unsigned-ota` of fw-esp for a test on the bench"
        );
    }
    RepeaterRole::with_extension(PortRadio, ext)
}

/// The extra heap of a repeater with an extension, for [`firmware!`]: as a repeater without an
/// uplink has, 48 KiB with `ota` for the WiFi driver of the OTA mode. A macro of its own because a
/// `cfg` inside `firmware!` asks for the features of the crate that calls it.
#[cfg(feature = "ota")]
#[doc(hidden)]
#[macro_export]
macro_rules! __repeater_ext_heap {
    () => {
        $crate::reexport::esp_alloc::heap_allocator!(size: 48 * 1024)
    };
}
/// The extra heap of a repeater with an extension, for [`firmware!`]: none without `ota`.
#[cfg(not(feature = "ota"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __repeater_ext_heap {
    () => {};
}

/// The blank repeater of [`firmware!`]: with feature `wifi` it holds the uplink add-on, with a
/// bridge feature the bridge (all zero as well).
#[doc(hidden)]
pub const fn blank_repeater() -> RepeaterRoleT {
    #[cfg(feature = "wifi-station")]
    {
        RepeaterRole::with_uplink(PortRadio, blank_node_uplink())
    }
    #[cfg(feature = "rs232-bridge")]
    {
        RepeaterRole::with_bridge(
            PortRadio,
            embermesh::bridge::Bridge::new(em_app::bridge::Rs232Port),
        )
    }
    #[cfg(feature = "espnow-bridge")]
    {
        RepeaterRole::with_bridge(
            PortRadio,
            embermesh::bridge::Bridge::new(em_app::bridge::EspNowPort),
        )
    }
    #[cfg(not(any(
        feature = "wifi-station",
        feature = "rs232-bridge",
        feature = "espnow-bridge"
    )))]
    {
        RepeaterRole::blank(PortRadio)
    }
}

/// The blank room server of [`firmware!`] (see [`blank_repeater`]).
#[doc(hidden)]
pub const fn blank_room_server() -> RoomServerRoleT {
    #[cfg(feature = "wifi-station")]
    {
        RoomServerRole::with_uplink(PortRadio, blank_node_uplink())
    }
    #[cfg(not(feature = "wifi-station"))]
    {
        RoomServerRole::blank(PortRadio)
    }
}

// The add-on's slot cap before the platform sets it is what fits without PSRAM.
const _: () =
    assert!(pure::net_limits::SLOTS_INTERNAL == embermesh::uplink::addon::DEFAULT_BROKER_CAP);

/// The repeater's and room server's uplink before boot: all zero, so the role static stays in
/// `.bss`.
#[cfg(feature = "wifi-station")]
const fn blank_node_uplink() -> NodeUplink {
    NodeUplink::blank(StaticUplink, embermesh::uplink::addon::Profile::Node)
}

/// How [`run`] reaches a role's broker uplink: it sets the slot cap before the boot and asks
/// after it whether the uplink is on. The defaults are for the roles without one.
pub trait UplinkGlue {
    /// Sets how many broker slots this board runs ([`broker_limit`]). Called before the boot.
    fn set_broker_cap(&mut self, _cap: usize) {}
    /// Whether the role's uplink is turned on (after the boot; see [`net_wanted`]).
    fn uplink_enabled(&self) -> bool {
        false
    }
}

impl UplinkGlue for CompanionRoleT {}
impl UplinkGlue for SensorRoleT {}
impl UplinkGlue for KissRoleT {}
// The repeater without an uplink or a bridge, with an extension or none.
impl<X: embermesh::extension::RepeaterExt> UplinkGlue for RepeaterExtRoleT<X> {}
#[cfg(any(feature = "rs232-bridge", feature = "espnow-bridge"))]
impl UplinkGlue for RepeaterRoleT {}
#[cfg(not(feature = "wifi-station"))]
impl UplinkGlue for RoomServerRoleT {}

impl UplinkGlue for ObserverRoleT {
    fn set_broker_cap(&mut self, cap: usize) {
        ObserverRole::set_broker_cap(self, cap);
    }

    fn uplink_enabled(&self) -> bool {
        true
    }
}

#[cfg(feature = "wifi-station")]
impl UplinkGlue for RepeaterRoleT {
    fn set_broker_cap(&mut self, cap: usize) {
        self.uplink_mut().set_broker_cap(cap);
    }

    fn uplink_enabled(&self) -> bool {
        use embermesh::uplink::addon::UplinkHook as _;
        self.uplink().enabled()
    }
}

#[cfg(feature = "wifi-station")]
impl UplinkGlue for RoomServerRoleT {
    fn set_broker_cap(&mut self, cap: usize) {
        self.uplink_mut().set_broker_cap(cap);
    }

    fn uplink_enabled(&self) -> bool {
        use embermesh::uplink::addon::UplinkHook as _;
        self.uplink().enabled()
    }
}

/// The log sink (a RAM ring, drained to USB where the role routes logs there).
pub static LOG: LogRing = LogRing::new();
/// BLE state shared with the mesh task (companion).
pub static BLE: BleShared = BleShared::new();
/// The TCP companion port's state shared with the mesh task (companion, feature
/// `companion-wifi`).
#[cfg(feature = "companion-wifi")]
pub static TCP: em_app::link::TcpShared = em_app::link::TcpShared::new();

/// The companion's links: USB and BLE, plus the TCP port with feature `companion-wifi`. Every
/// reply goes to the app that asked, with copies to the others where they fit ([`MultiLink`]).
#[cfg(not(feature = "companion-wifi"))]
pub type CompanionLinkT = MultiLink<UsbLink, BleLink>;
/// The companion's links: USB and BLE, plus the TCP port with feature `companion-wifi`. Every
/// reply goes to the app that asked, with copies to the others where they fit ([`MultiLink`]).
#[cfg(feature = "companion-wifi")]
pub type CompanionLinkT = MultiLink<MultiLink<UsbLink, BleLink>, em_app::link::TcpLink>;

/// The companion's link of [`firmware!`] (see [`CompanionLinkT`]).
#[doc(hidden)]
pub fn companion_link() -> CompanionLinkT {
    let link = MultiLink::new(UsbLink(&USB), BleLink(&BLE));
    #[cfg(feature = "companion-wifi")]
    let link = MultiLink::new(link, em_app::link::TcpLink(&TCP));
    link
}
/// The hardware entropy source in its cell.
pub(crate) static RNG: RngCell<EspEntropy> = RngCell::new();

/// The app descriptor's project name of the T-Deck images (feature `tdeck-ui`, the companion
/// only). It names the board, because the RAK3112 has the same partition table: `cargo xtask`
/// reads it from a node to tell the two apart (`TDECK_PROJECT` in xtask, which also accepts the
/// older `lilygo-tdeck`).
pub const TDECK_PROJECT_NAME: &str = pure::board_hw::TDECK_NAMES.companion;

/// The app descriptor's project name for the role this image is built as on `spec`'s board.
///
/// A board with a marker ([`BoardSpec::marker`]: the T-Deck, the Heltec V4 and V4-R8, which share
/// a partition table with another board, and the Heltec V3) names itself, `embermesh-<alias>-<role>`, so a flasher
/// can tell its images apart. Those boards have no uplink or bridge images (`cargo xtask` builds
/// none, and the longest such name would not fit); a build of one for checks carries the plain
/// role's name, which still names the right board. Every other board's image is
/// `embermesh-<role>`, with the role as `cargo xtask` names it (the descriptor field holds 31
/// bytes, so the two bridge images are `embermesh-bridge-rs232` and `embermesh-bridge-espnow`).
/// The uplink and bridge images share a binary with the plain role: their features tell them
/// apart.
pub const fn project_name(spec: &BoardSpec, kind: RoleKind) -> &'static str {
    if let Some(n) = spec.marker {
        return match kind {
            RoleKind::Companion => n.companion,
            RoleKind::Repeater => n.repeater,
            RoleKind::RoomServer => n.room_server,
            RoleKind::Sensor => n.sensor,
            RoleKind::KissModem => n.kiss,
            RoleKind::Observer => n.observer,
        };
    }
    match kind {
        RoleKind::Companion => "embermesh-companion",
        RoleKind::Repeater if cfg!(feature = "espnow-bridge") => "embermesh-bridge-espnow",
        RoleKind::Repeater if cfg!(feature = "rs232-bridge") => "embermesh-bridge-rs232",
        RoleKind::Repeater if cfg!(feature = "wifi-station") => "embermesh-repeater-uplink",
        RoleKind::Repeater => "embermesh-repeater",
        RoleKind::RoomServer if cfg!(feature = "wifi-station") => "embermesh-room-server-uplink",
        RoleKind::RoomServer => "embermesh-room-server",
        RoleKind::Sensor => "embermesh-sensor",
        RoleKind::KissModem => "embermesh-kiss",
        RoleKind::Observer => "embermesh-observer",
    }
}

/// Emits the ESP-IDF app descriptor (`esp_app_desc_t`) of an EmberMesh image: the firmware
/// version from `embermesh::version` (what `ver` reports, without the `v`), `$name` as the
/// project name, and the build date and time from `SOURCE_DATE_EPOCH` (else the build time), so a
/// flasher, `esptool image_info` or an OTA tool can tell what an image is. Fails the build when
/// a string does not fit its field (version and project name 31 bytes, date and time 15).
#[macro_export]
macro_rules! app_desc {
    ($name:expr) => {
        const _: () = {
            assert!(
                $crate::APP_DESC_VERSION.len() < 32,
                "app descriptor version is too long"
            );
            assert!($name.len() < 32, "app descriptor project name is too long");
            assert!(!$name.is_empty(), "app descriptor project name is empty");
        };
        $crate::reexport::esp_bootloader_esp_idf::esp_app_desc!(
            $crate::APP_DESC_VERSION,
            $name,
            $crate::APP_DESC_TIME,
            $crate::APP_DESC_DATE,
            $crate::reexport::esp_bootloader_esp_idf::ESP_IDF_COMPATIBLE_VERSION,
            $crate::reexport::esp_bootloader_esp_idf::MMU_PAGE_SIZE,
            0,
            u16::MAX,
            $crate::reexport::esp_bootloader_esp_idf::SECURE_VERSION
        );
    };
}

/// The app descriptor's `version`: the firmware version, `1.19.0.1`.
#[doc(hidden)]
pub const APP_DESC_VERSION: &str = embermesh::version::VERSION;
/// The app descriptor's build time and date. Constants of this crate, whose build script sets the
/// variables: the macro also runs in crates that have none.
#[doc(hidden)]
pub const APP_DESC_TIME: &str = env!("EM_BUILD_ISO_TIME");
#[doc(hidden)]
pub const APP_DESC_DATE: &str = env!("EM_BUILD_ISO_DATE");

/// Re-exports the generated `main` of [`firmware!`] needs.
#[doc(hidden)]
pub mod reexport {
    pub use esp_alloc;
    pub use esp_bootloader_esp_idf;
    pub use esp_hal;
    pub use esp_rtos;
    pub use static_cell::{ConstStaticCell, StaticCell};
    // coex-spike, companion-wifi and tdeck-ui: the role goes to the heap (the PSRAM).
    #[cfg(any(
        feature = "coex-spike",
        feature = "companion-wifi",
        feature = "tdeck-ui"
    ))]
    pub extern crate alloc;
}

/// What [`early_init`] hands to [`run`].
pub struct Early {
    /// The board's pins and parked rails.
    pub board: BoardParts,
    /// What is left of the chip.
    pub chip: ChipParts,
    /// Why the chip last reset.
    pub reset: ResetInfo,
    /// The role this binary runs.
    pub kind: RoleKind,
    /// The previous run asked for this boot to run the OTA mode (the retained request, taken
    /// and cleared at boot, so it holds for one boot).
    pub ota_mode: bool,
    /// The seed of the OTA hotspot's one-session WPA2 key, left by `start ota` in password mode
    /// (taken and cleared at boot, like the request).
    ota_key_seed: Option<[u32; 3]>,
}

impl core::fmt::Debug for Early {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Early")
            .field("reset", &self.reset)
            .field("kind", &self.kind)
            .field("ota_mode", &self.ota_mode)
            .field("ota_key_seed", &self.ota_key_seed.map(|_| ".."))
            .finish_non_exhaustive()
    }
}

/// Step 1 of the boot: the HAL, the reset reason, the board (rails and LEDs parked), the heap,
/// the logger. Call first in `main`, before the scheduler starts; `has_ext` is the role's
/// `Role::HAS_EXT`, for the boot log; `internal_heap` adds the
/// internal heap regions (`esp_alloc::heap_allocator!`).
///
/// Nothing allocates before the heap is set up here: the HAL init and [`BoardDef::take`] do
/// not. In the `psram` builds the PSRAM goes in first, so plain allocations land there, and
/// `internal_heap` runs after it (esp-alloc has three region slots: the PSRAM, the reclaimed
/// bootloader RAM and the role's extra heap).
pub fn early_init<B: BoardDef>(
    kind: RoleKind,
    has_ext: bool,
    internal_heap: impl FnOnce(),
) -> Early {
    // The T-Deck's System info measures the main stack's depth: paint it before anything runs.
    #[cfg(feature = "tdeck-ui")]
    #[allow(unsafe_code)] // The one call; the reason is in the SAFETY comment.
    // SAFETY: this is the first thing `early_init` does, which `main` calls first on the main
    // stack, before the scheduler or any other context runs.
    unsafe {
        chip::sysmem::paint_stack();
    }
    // The chip's maximum; the T-Deck's own choice there (`CPU_CLOCK`, at the end of the file).
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CPU_CLOCK));
    let reset = boot::take_reset_info();
    let ota_mode = retained::take_ota_request();
    let ota_key_seed = retained::take_ota_key();
    // Before any board pin: an image for a board without octal PSRAM must not drive the PSRAM
    // bus of a chip that has one (and the other way round). Halts here on such a chip. Only the
    // boards with the guard carry the code (the spec is a constant here).
    let psram_check = if B::SPEC.efuse_guard {
        Some(chip::efuse::check(B::SPEC.psram, B::SPEC.manufacturer))
    } else {
        None
    };
    #[cfg_attr(not(feature = "psram"), allow(unused_mut))]
    let (board, mut chip) = B::take(p);
    #[cfg(feature = "psram")]
    if let Some(psram) = chip.psram.take() {
        match B::SPEC.psram {
            // Never probed: the probe would drive pins that are other lines on this board.
            board::PsramKind::None => {}
            board::PsramKind::Quad2M => {
                chip::psram::add_heap(psram, esp_hal::psram::PsramMode::QuadSpi);
            }
            board::PsramKind::Octal8M => {
                chip::psram::add_heap(psram, esp_hal::psram::PsramMode::OctalSpi);
            }
        }
    }
    internal_heap();
    let level = if cfg!(feature = "verbose-logs") {
        level_policy(kind, false)
    } else {
        default_level(kind)
    };
    em_app::log::init_logger(&LOG, level);
    // WARN, not INFO: the images built with `warn-logs` keep it, so every boot shows on the
    // console with the version (operators and soak monitors count boots by it).
    warn!(
        "{FIRMWARE_VERSION} ({BUILD_DATE}) {} on {}",
        role_label(kind),
        B::SPEC.manufacturer
    );
    if let Some(m) = reset.panic.filter(|m| m.is_panic()) {
        error!(
            "previous run ended in a panic: {}, {} in a row",
            m.source.label(),
            m.consecutive
        );
    }
    if reset.carried > 0 {
        warn!(
            "boot: {} unclean boot(s) in a row carried in (fault console at {})",
            reset.carried,
            panic_limit(has_ext)
        );
    }
    if ota_mode {
        info!("boot: OTA mode requested");
    }
    if let Some((embedded, verdict)) = psram_check {
        info!(
            "efuse: embedded PSRAM {}, board {:?}",
            embedded.label(),
            B::SPEC.psram
        );
        if verdict == pure::board_hw::PsramVerdict::Mismatch {
            warn!(
                "efuse: the chip reports {} embedded PSRAM, not this board's; check the image",
                embedded.label()
            );
        }
    }
    B::log_boot();
    if cfg!(feature = "psram") {
        match chip::psram::psram_bytes() {
            0 if B::SPEC.psram == board::PsramKind::None => {
                info!("psram: none on this board, internal heap only")
            }
            0 => warn!("psram: none detected, internal heap only"),
            n => info!("psram: {} KiB in the heap", n / 1024),
        }
    }
    Early {
        board,
        chip,
        reset,
        kind,
        ota_mode,
        ota_key_seed,
    }
}

/// Starts the esp-rtos scheduler (and with it the embassy time driver) on TIMG0's timer 0 and
/// software interrupt 0, which it takes out of `chip`, with no light sleep. Call once, after
/// [`early_init`].
pub fn start_scheduler(chip: &mut ChipParts) {
    start_scheduler_inner(chip, false);
}

/// [`start_scheduler`] for the role `kind`: with the light-sleep idle hook in a build with feature
/// `light-sleep` and a role that sleeps ([`light_sleep_role`]); any other role (a companion under
/// Bluetooth, the KISS modem) gets the plain scheduler, so a build that has the feature by
/// mistake never sleeps.
pub fn start_scheduler_for(chip: &mut ChipParts, kind: RoleKind) {
    start_scheduler_inner(chip, light_sleep_role(kind));
}

fn start_scheduler_inner(chip: &mut ChipParts, sleeps: bool) {
    #[cfg(not(feature = "light-sleep"))]
    let _ = sleeps;
    match (chip.timg0.take(), chip.sw_int0.take()) {
        (Some(timg0), Some(sw0)) => {
            let timg0 = esp_hal::timer::timg::TimerGroup::new(timg0);
            // The servers with light sleep: esp-rtos sleeps from its idle hook while no wake
            // lock is held. `power` takes the lock first and keeps it until the policy allows
            // the sleep (see `power`), so the chip never sleeps before the first step.
            #[cfg(feature = "light-sleep")]
            if sleeps && let Some(lpwr) = chip.lpwr.take() {
                let sleep = esp_rtos::sleep::configure(lpwr);
                esp_rtos::start_with_idle_hook(timg0.timer0, sw0, sleep.light_sleep_hook);
                power::init();
                return;
            }
            esp_rtos::start(timg0.timer0, sw0);
        }
        // Only a second call gets here; the scheduler already runs.
        _ => warn!("scheduler: already started"),
    }
}

/// The role's display name (also the version line of the boot log).
fn role_label(kind: RoleKind) -> &'static str {
    match kind {
        RoleKind::Companion => "Companion",
        RoleKind::Repeater => "Repeater",
        RoleKind::RoomServer => "Room server",
        RoleKind::Sensor => "Sensor",
        RoleKind::KissModem => "KISS modem",
        RoleKind::Observer => "Observer",
    }
}

/// The reset reason text of `reset` (`get pwrmgt.bootreason`, the boot log).
fn reset_text(reset: &ResetInfo) -> heapless::String<REASON_LEN> {
    reset_reason_text_por::<false>(ESP32S3_LABELS, reset.reason, reset.panic)
}

// --- helpers ----------------------------------------------------------------------------------

/// Spawns `$task` on `$spawner`, logging a failure to create it.
macro_rules! spawn {
    ($spawner:expr, $what:literal, $task:expr) => {
        match $task {
            Ok(token) => $spawner.spawn(token),
            Err(e) => error!("cannot spawn {}: {:?}", $what, e),
        }
    };
}

/// The USB mode of a role: servers take every byte as console input; the companion demultiplexes
/// frames and text.
pub fn usb_mode(kind: RoleKind) -> UsbMode {
    match kind {
        RoleKind::KissModem => UsbMode::Raw,
        RoleKind::Repeater | RoleKind::RoomServer | RoleKind::Sensor | RoleKind::Observer => {
            UsbMode::Console
        }
        RoleKind::Companion => UsbMode::Companion,
    }
}

/// The mode the wired link runs in: [`usb_mode`], except that a `dev-stats` (or `coex-spike`)
/// companion runs its USB as a console so its log (the heap lines) can be read; it is then
/// reachable over BLE only. So does a T-Deck companion built with `verbose-logs` (the bench build,
/// `VERBOSE=1 cargo xtask build`), so its display and input lines can be read.
fn link_mode(kind: RoleKind) -> UsbMode {
    if (cfg!(feature = "dev-stats")
        || cfg!(feature = "coex-spike")
        || cfg!(all(feature = "tdeck-ui", feature = "verbose-logs")))
        && kind == RoleKind::Companion
    {
        UsbMode::Console
    } else {
        usb_mode(kind)
    }
}

/// Writes to the USB console, best effort.
fn out_write(out: &mut UsbConsole, data: &[u8]) {
    use embermesh::link::Console as _;
    out.write(data);
}

/// Feeds the watchdog between boot steps, before the board task takes it over.
fn feed(dog: &mut Option<Dog>) {
    if let Some(d) = dog.as_mut() {
        d.feed();
    }
}

/// Lets the USB task drain what was just written before a reset.
async fn settle() {
    Timer::after_millis(100).await;
}

/// Erases the bond window and `/lfs` one block at a time, feeding the watchdog and yielding to
/// the USB task between blocks.
async fn erase_all(dog: &mut Option<Dog>) -> bool {
    for i in 0..chip::flash::DATA_BLOCKS {
        if chip::flash::erase_data_block(i).is_err() {
            return false;
        }
        if let Some(d) = dog.as_mut() {
            d.feed();
        }
        embassy_futures::yield_now().await;
    }
    true
}

/// The fault console: after repeated unclean boots the mesh does not start; the USB console
/// offers `reboot`, `dfu` (the ROM download mode) and `erase` (bonds and `/lfs`).
/// `companion_usb` says the USB task runs in companion mode, where input counts only after a text
/// byte: the user is told. `layout_ok` says the flash was installed (the partition table on the
/// chip passed the check): `erase` erases nothing unless the bond and `/lfs` windows are where
/// this build expects them.
async fn fault_console(mut dog: Option<Dog>, layout_ok: bool, companion_usb: bool) -> ! {
    if !layout_ok {
        error!("flash layout mismatch; the fault console will not erase");
    }
    let mut console = FaultConsole::new();
    let mut out = UsbConsole(&USB);
    let mut buf = [0u8; 32];
    warn!("fault console: the mesh is not running");
    out_write(&mut out, BANNER.as_bytes());
    if companion_usb {
        out_write(
            &mut out,
            b"(USB is in companion mode: type text, not frames, to reach this console)\r\n> ",
        );
    }
    loop {
        if let Either::First(n) = select(USB.console_rx.read(&mut buf), Timer::after_secs(2)).await
        {
            for &b in &buf[..n] {
                match console.feed(b) {
                    Some(FaultCmd::Reboot) => {
                        out_write(&mut out, b"rebooting\r\n");
                        settle().await;
                        boot::reboot();
                    }
                    Some(FaultCmd::Dfu) => {
                        out_write(&mut out, b"entering the ROM download mode\r\n");
                        settle().await;
                        boot::reboot_to_bootloader();
                    }
                    Some(FaultCmd::Erase) if !layout_ok => {
                        out_write(&mut out, b"erase refused: flash layout mismatch\r\n> ");
                    }
                    Some(FaultCmd::Erase) => {
                        let done = erase_all(&mut dog).await;
                        out_write(
                            &mut out,
                            if done {
                                b"erased bonds and /lfs\r\n> "
                            } else {
                                b"erase failed\r\n> "
                            },
                        );
                    }
                    None => {}
                }
            }
        }
        if let Some(d) = dog.as_mut() {
            d.feed();
        }
    }
}

// --- board task ----------------------------------------------------------------------------

/// How often the board task looks at the watchdog.
const FEED_PERIOD: Duration = Duration::from_secs(5);
/// Warn only once the mesh loop has been silent for longer than its longest sleep and a feed
/// period plus a 5 s margin (the watchdog still resets at 30 s).
const SILENT_WARN: Duration =
    Duration::from_millis(em_app::mesh_task::MAX_SLEEP_MS as u64 + FEED_PERIOD.as_millis() + 5_000);
/// The mesh heartbeat must move without a gap longer than [`SILENT_WARN`] for this long before the
/// run counts as healthy and the unclean-boot marker is cleared.
pub(crate) const HEALTHY_AFTER: Duration = Duration::from_secs(60);

/// How often a `dev-stats` build logs the heap.
#[cfg(feature = "dev-stats")]
const STATS_PERIOD: Duration = Duration::from_secs(60);

/// The watchdog feed, gated on the mesh heartbeat, and the healthy-run mark.
#[embassy_executor::task]
pub async fn board_task(mut dog: Option<Dog>) -> ! {
    #[cfg(feature = "dev-stats")]
    let mut last_stats = Instant::now();
    let mut last_fed = Instant::now();
    let mut warned = false;
    let mut health = pure::health::HealthyRun::new(
        Instant::now().as_millis(),
        wdt::heartbeat(),
        SILENT_WARN.as_millis(),
        HEALTHY_AFTER.as_millis(),
    );
    loop {
        Timer::after(FEED_PERIOD).await;
        // The USB bus and the time asleep, and the end of the awake window (light sleep).
        #[cfg(feature = "light-sleep")]
        power::tick();
        if health.observe(Instant::now().as_millis(), wdt::heartbeat()) {
            boot::mark_healthy();
            #[cfg(feature = "handheld-ota")]
            handheld::ble_ota::running_confirmed();
            info!("boot: healthy, unclean-boot count cleared");
        }
        if let Some(d) = dog.as_mut() {
            if d.feed_if_alive() {
                last_fed = Instant::now();
                warned = false;
            } else if last_fed.elapsed() > SILENT_WARN && !warned {
                warned = true;
                warn!(
                    "watchdog: the mesh loop has not run for {} s",
                    last_fed.elapsed().as_secs()
                );
            }
        }
        #[cfg(feature = "dev-stats")]
        if last_stats.elapsed() >= STATS_PERIOD {
            last_stats = Instant::now();
            let heap = esp_alloc::HEAP.stats();
            info!(
                "stats: up {} s, heap {} free, {} used of {}; usb chunks dropped {}; log lines dropped {}",
                Instant::now().as_secs(),
                esp_alloc::HEAP.free(),
                heap.current_usage,
                heap.size,
                wired::tx_dropped(),
                LOG.dropped()
            );
            chip::entropy_probe::log("periodic");
        }
    }
}

/// How long a halt waits for the radio to confirm its sleep.
const SLEEP_WAIT_MS: u32 = 500;

// --- the mesh hooks ---------------------------------------------------------------------------

/// Platform actions around the mesh loop.
struct Hooks {
    spec: &'static BoardSpec,
    radio: em_radio::RadioControl,
    ble: Option<&'static BleShared>,
    /// The rails parked for the whole run; held at the pad before deep sleep.
    parked: Parked,
    /// The board's pin for deep sleep known only at boot ([`BoardParts::off_pin`]).
    off_pin: Option<(u8, Level)>,
    /// The platform file in the mesh loop's hands.
    #[cfg(feature = "handheld-ota")]
    platform_file: Option<PlatformFile>,
}

impl MeshHooks for Hooks {
    fn after_step(&mut self, prefs: &NodePrefs, now_secs: u32, slew_lead_secs: u32) {
        wdt::beat();
        // Light sleep follows the stored `powersaving` and the radio's state, every step.
        #[cfg(feature = "light-sleep")]
        power::on_step(prefs.powersaving_enabled != 0, self.radio.is_busy());
        // Only a plausible time: an unset clock must not overwrite a valid retained one.
        if now_secs > MIN_VALID_TIME && retained::store(now_secs) {
            retained::store_lead(now_secs, slew_lead_secs);
        }
        if let Some(ble) = self.ble {
            ble.set_name(ble_params(prefs).name);
            // The T-Deck's screen switches Bluetooth live: the pref decides whether the host
            // advertises and keeps a link (no change, no signal).
            #[cfg(feature = "tdeck-ui")]
            ble.set_enabled(prefs.ble_disabled == 0);
        }
        board::note_ota_prefs(prefs);
        // The PA fan's settings (`set fan`, `set fan.lo`, `set fan.hi`), every step.
        #[cfg(feature = "pa-fan")]
        if self.spec.fan.is_some() {
            fan::note_prefs(prefs.fan_mode, prefs.fan_lo, prefs.fan_hi);
        }
        // Bluetooth updates are refused while the PIN is the default one anyone may know.
        #[cfg(feature = "handheld-ota")]
        handheld::ota::note_ble_pin_default(
            ble_params(prefs).passkey == em_app::ble::DEFAULT_PASSKEY,
        );
    }

    /// The T-Deck's on-device UI: hands the companion's UI side to the bridge with what the
    /// platform knows (version, Bluetooth state, the last battery reading, the GPS).
    #[cfg(feature = "tdeck-ui")]
    fn ui_exchange(
        &mut self,
        role: &mut dyn embermesh::ui_tap::UiRole,
        sys: &mut embermesh::role::Sys<'_>,
    ) {
        use embermesh::link::CompanionLink as _;
        let ble = em_ui::model::BleInfo {
            enabled: self.ble.is_some_and(|b| b.is_enabled()),
            connected: self.ble.is_some_and(|b| BleLink(b).is_connected()),
            bonded: None,
            // Filled from the node's stored PIN by the bridge.
            pin: None,
        };
        let facts = em_app::ui_bridge::PlatformFacts {
            firmware: FIRMWARE_VERSION,
            build: BUILD_DATE,
            battery: tdeck::battery::reading(),
            gps: tdeck::gps::ui_status(),
            ble,
            radio_state: None,
            system: Some(em_app::ui_bridge::SystemRead(tdeck::sysinfo::read)),
        };
        em_app::ui_bridge::UI_BRIDGE.exchange(role, sys, &facts);
        // Keys the storage task asked for, handed over from the role here (never logged).
        tdeck::sd_task::serve_keys(role);
        // WiFi settings saved on the screen, into the prefs (`wifi.ssid`, `wifi.pwd`); the
        // station already uses them. Only the UI's update settings make these: never the CLI,
        // the app or the web page. Wiped when dropped; never logged.
        #[cfg(feature = "handheld-ota")]
        if let Some(w) = handheld::ota::take_wifi_for_prefs() {
            let pwd = w.pwd.as_ref().map(|p| p.as_bytes());
            if !role.ui_set_wifi(w.ssid.as_bytes(), pwd) {
                warn!("ota: the WiFi settings were not stored in the prefs");
            }
        }
    }

    /// The T-Deck's card rollback counters (`/sd_ctr`), when the storage task has new ones.
    #[cfg(all(feature = "tdeck-ui", not(feature = "handheld-ota")))]
    fn take_platform_file(
        &mut self,
        buf: &mut [u8; em_app::mesh_task::PLATFORM_FILE_MAX],
    ) -> Option<(&'static str, usize)> {
        tdeck::sd_task::take_counters(buf)
    }

    #[cfg(all(feature = "tdeck-ui", not(feature = "handheld-ota")))]
    fn platform_file_written(&mut self, ok: bool) {
        tdeck::sd_task::counters_written(ok);
    }

    /// The first of the handheld's small files that waits, in the order of [`PlatformFile::next`]; the
    /// result goes back to the one written.
    #[cfg(feature = "handheld-ota")]
    fn take_platform_file(
        &mut self,
        buf: &mut [u8; em_app::mesh_task::PLATFORM_FILE_MAX],
    ) -> Option<(&'static str, usize)> {
        let (file, taken) = PlatformFile::next(|f| match f {
            PlatformFile::Counters => tdeck::sd_task::take_counters(buf),
            PlatformFile::Settings => {
                let n = handheld::ota::take_settings_file(buf)?;
                Some((pure::handheld_ota::config_file::PATH, n))
            }
            PlatformFile::Trust => {
                let n = handheld::ble_ota::take_trust_file(buf)?;
                Some((pure::handheld_ota::ble::TRUST_PATH, n))
            }
            #[cfg(feature = "lua-apps")]
            PlatformFile::Approval => tdeck::app_shelf::take_file(buf),
            #[cfg(feature = "lua-apps")]
            PlatformFile::Sound => tdeck::app_volume::take_file(buf),
            #[cfg(not(feature = "lua-apps"))]
            PlatformFile::Approval | PlatformFile::Sound => None,
        })?;
        self.platform_file = Some(file);
        Some(taken)
    }

    #[cfg(feature = "handheld-ota")]
    fn platform_file_written(&mut self, ok: bool) {
        let Some(file) = self.platform_file.take() else {
            return;
        };
        match file {
            PlatformFile::Counters => tdeck::sd_task::counters_written(ok),
            PlatformFile::Settings => handheld::ota::settings_file_written(ok),
            PlatformFile::Trust => handheld::ble_ota::trust_file_written(ok),
            #[cfg(feature = "lua-apps")]
            PlatformFile::Approval => tdeck::app_shelf::file_written(ok),
            #[cfg(feature = "lua-apps")]
            PlatformFile::Sound => tdeck::app_volume::file_written(ok),
            #[cfg(not(feature = "lua-apps"))]
            PlatformFile::Approval | PlatformFile::Sound => {}
        }
        if file.turn_again(ok) {
            em_app::MESH.raise(embermesh::role::MeshEvent::TIMER);
        }
    }

    /// The T-Deck: one last exchange that produces a snapshot of the contacts and channels, so
    /// the storage task can write it during the hold.
    #[cfg(feature = "tdeck-ui")]
    fn ui_halt_exchange(
        &mut self,
        role: &mut dyn embermesh::ui_tap::UiRole,
        sys: &mut embermesh::role::Sys<'_>,
    ) {
        em_app::ui_bridge::SD.request_snapshot();
        self.ui_exchange(role, sys);
    }

    /// The T-Deck: the storage task stops a backup, writes its waiting journal records, commits,
    /// and writes the last snapshot before the halt (at most `HALT_HOLD_MS`). An app that runs is closed,
    /// and what it has changed is saved in that time.
    #[cfg(feature = "tdeck-ui")]
    fn announce_halt(&mut self, _h: Halt) -> u32 {
        #[cfg(feature = "lua-apps")]
        tdeck::app_shelf::halt();
        tdeck::sd_task::prepare_halt()
    }

    /// The T-Deck: the hold ends as soon as the storage task is done.
    #[cfg(feature = "tdeck-ui")]
    fn halt_hold_done(&mut self) -> bool {
        tdeck::sd_task::halt_done()
    }

    /// The upload server's reboot: after a good upload (into the new image), or when the OTA
    /// mode's idle window ends.
    fn take_halt(&mut self) -> Option<Halt> {
        #[cfg(feature = "ota")]
        if net::ota_http::OTA.take_reboot() {
            return Some(Halt::Reboot(RebootKind::Normal));
        }
        None
    }

    fn on_storage_usage(&mut self, usage: embermesh::storage::StorageUsage) {
        board::cache_storage_usage(usage);
    }

    fn on_factory_reset(&mut self) {
        // Before anything is erased. This task writes their files too, so none is on its way.
        #[cfg(feature = "lua-apps")]
        {
            tdeck::app_shelf::forget();
            tdeck::app_volume::forget();
        }
        // The bonds go before the halt/reboot, with or without a BLE task.
        match chip::flash::erase_bond_region() {
            Ok(()) => info!("factory reset: bond region erased"),
            // The flash layout check failed at boot, so the bond window is not installed and
            // cannot be erased. Bonds an earlier firmware wrote there may remain. The erase-pending
            // marker the role wrote stays set, so a boot with a valid layout erases them.
            Err(FlashFault::ReadOnly) => {
                warn!("bond region not erased: flash layout mismatch, old bonds may remain")
            }
            Err(e) => {
                // Rebooting with the old LTKs in flash would defeat the reset; the next boot
                // retries the erase.
                error!("factory reset: bond region erase failed: {e:?}");
                boot::record_and_reset(PanicSource::BondErase);
            }
        }
        if let Some(ble) = self.ble {
            ble.request_factory_reset();
        }
    }

    fn halt(&mut self, h: Halt) -> ! {
        #[cfg(feature = "light-sleep")]
        power::set_maintenance(true);
        // The thread executor stops here; the radio executor (interrupt driven) can still put
        // the chip to sleep: wait for its acknowledgement.
        self.radio.sleep();
        let mut waited = 0;
        while !self.radio.is_slept() && waited < SLEEP_WAIT_MS {
            embassy_time::block_for(Duration::from_millis(5));
            waited += 5;
        }
        if !self.radio.is_slept() {
            warn!("halt: the radio did not confirm its sleep in {SLEEP_WAIT_MS} ms");
        }
        match h {
            Halt::Reboot(RebootKind::Normal | RebootKind::BleOta) => boot::reboot(),
            // A restart too: the boot check puts the chip to sleep. The retained mark also holds
            // when the one in the flash could not be written. Only a server role asks for it.
            Halt::Hibernate => {
                #[cfg(feature = "low-battery")]
                retained::set_hibernating();
                boot::reboot()
            }
            // The next boot runs the OTA mode (the retained request, taken at boot).
            Halt::Reboot(RebootKind::WifiOta) => {
                retained::set_ota_request();
                boot::reboot()
            }
            Halt::Reboot(RebootKind::Bootloader) => boot::reboot_to_bootloader(),
            Halt::PowerOff | Halt::LowBattery | Halt::LowBatteryNotified => self.power_off(),
        }
    }
}

impl Hooks {
    /// Deep sleep in ZephCore's order: the radio is already asleep (`halt` asked first), then its
    /// NRESET held low, the board's rails off, then deep sleep with the wake button armed
    /// ([`boot::deep_sleep`] waits for the confirming press to be released first).
    fn power_off(&mut self) -> ! {
        // One critical section from the first hold to the sleep: the radio executor (interrupt
        // driven) cannot run in between and drive NRESET again.
        CriticalSectionMutex::new(()).lock(|_| {
            hold_for_sleep(self.spec, &mut self.parked, self.off_pin);
            boot::deep_sleep(self.spec.wake_button)
        })
    }
}

/// Holds the board's pins for deep sleep. Call it in the critical section that ends in the sleep.
///
/// The digital pads lose their drivers in deep sleep, so every level that must stay is held
/// at the pad: NRESET (a floating NRESET could wake the radio into standby), the rails parked
/// for the whole run, and the board's `off_pins`. On a board whose radio hangs on a power chip
/// (feature `axp2101`) that rail goes off last, once no pad drives the radio high.
fn hold_for_sleep(spec: &BoardSpec, parked: &mut Parked, off_pin: Option<(u8, Level)>) {
    chip::hold_pin(spec.lora_nreset, Level::Low);
    for out in parked.iter_mut() {
        out.set_pad_hold(true);
    }
    // The pin the board only knew at boot first (a FEM's control line), then the spec's (the
    // FEM's enable and supply after it).
    if let Some((gpio, level)) = off_pin {
        chip::hold_pin(gpio, level);
    }
    for &(gpio, level) in spec.off_pins {
        chip::hold_pin(gpio, level);
    }
    #[cfg(feature = "axp2101")]
    chip::pmu::radio_rail_off();
}

// --- the run ----------------------------------------------------------------------------------

/// Whether this build sleeps between events: a light-sleep image of a role that has the setting.
pub const fn light_sleep_role(kind: RoleKind) -> bool {
    cfg!(feature = "light-sleep")
        && matches!(
            kind,
            RoleKind::Repeater | RoleKind::RoomServer | RoleKind::Sensor
        )
}

/// The build-time values of `spec`'s board for the role `kind`. `powersaving` is on for a new node
/// of a light-sleep repeater or room server only when [`pure::power::DEFAULT_ON`] says so (ZephCore
/// defaults it on there); a node that already stored the setting keeps it.
fn build_defaults(spec: &BoardSpec, kind: RoleKind) -> BuildDefaults {
    BuildDefaults {
        tx_power_dbm: default_tx_dbm(spec),
        max_tx_power_dbm: Some(spec.lora.max_power_dbm),
        powersaving_default: u8::from(
            pure::power::DEFAULT_ON
                && light_sleep_role(kind)
                && matches!(kind, RoleKind::Repeater | RoleKind::RoomServer),
        ),
        rx_boost_default: u8::from(spec.rx_boost_default),
        ..BuildDefaults::default()
    }
}

/// The SX126x setting a fresh node of `spec`'s board starts with, dBm: the board's own default
/// (a FEM board starts lower) or ZephCore's 22, never above the board's cap.
const fn default_tx_dbm(spec: &BoardSpec) -> i8 {
    pure::board_hw::default_tx_power_dbm(
        spec.default_tx_dbm,
        DEFAULT_TX_DBM,
        spec.lora.max_power_dbm,
    )
}

/// ZephCore's default TX power (`CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` unset), dBm.
const DEFAULT_TX_DBM: i8 = 22;

/// The CLI facts of this build.
fn cli_caps(kind: RoleKind, spec: &BoardSpec) -> CliCaps {
    CliCaps {
        role: match kind {
            RoleKind::Repeater => CliRole::Repeater,
            RoleKind::Companion => CliRole::Companion,
            RoleKind::RoomServer => CliRole::RoomServer,
            RoleKind::Sensor => CliRole::Sensor,
            // The observer has its own CLI; the caps are unused.
            RoleKind::Observer => CliRole::Repeater,
            // The KISS modem has no CLI; the caps are unused.
            RoleKind::KissModem => CliRole::Repeater,
        },
        dfu: DfuSupport::Esp32S3,
        // `ota.ap` only where the hotspot exists (not on the uplink images).
        ota_hotspot: board::ota_ap_role(kind),
        // The light-sleep images apply the setting (and answer `get pm`); the others store it.
        power_saving: if light_sleep_role(kind) {
            PowerSaving::LightSleep
        } else {
            PowerSaving::Stored
        },
        pwrmgt: false,
        auto_shutdown: false,
        radio_led: spec.radio_led,
        hb_led: spec.hb_led,
        battery_full_mv: spec.battery_full_mv,
        build: build_defaults(spec, kind),
        // `wifi.*` on the companion of an image with its WiFi.
        companion_wifi: cfg!(feature = "companion-wifi") && kind == RoleKind::Companion,
        // The T-Deck's UI wakes its screen for a message and reads the pref again while it runs.
        screen_wake: cfg!(feature = "tdeck-ui") && kind == RoleKind::Companion,
        ..CliCaps::repeater()
    }
}

/// Runs the firmware from step 2 of the boot on: never returns. `link` is the companion link
/// ([`NullLink`] for the servers); `driver` is the role's blank (see [`firmware!`]).
pub async fn run<B, Ro, L>(
    spawner: Spawner,
    early: Early,
    driver: &'static mut Driver<Ro>,
    mut link: L,
) -> !
where
    B: BoardDef,
    Ro: Role + RoleInfo + BootInPlace<Store> + Persist<Store> + UplinkGlue,
    L: CompanionLink,
{
    let Early {
        board,
        chip,
        reset,
        kind,
        ota_mode,
        ota_key_seed,
    } = early;
    let BoardParts {
        spec,
        lora,
        leds,
        wake,
        parked,
        uart0_pins,
        off_pin,
        battery,
        #[cfg(feature = "pa-fan")]
        fan,
        #[cfg(feature = "rs232-bridge")]
        bridge_uart,
    } = board;
    let ChipParts {
        flash,
        rng,
        adc1,
        bt,
        // The observer's network side; started by the observer images only.
        wifi,
        sha,
        rsa,
        usb,
        uart0,
        timg0: _,
        timg1,
        sw_int0: _,
        sw_int1,
        sw_int2,
        lpwr: _lpwr,
        // Taken by `early_init` in the `psram` builds.
        psram: _,
        #[cfg(feature = "tdeck-ui")]
        dma_ch0,
    } = chip;

    // (2) The flash windows (checked against the partition table; a mismatch leaves every
    // region read-only: the store opens degraded and nothing is written), then the OTA boot
    // check: a new image on its second unclean boot in a row is reverted to the old slot, before
    // the fault console would run.
    let layout_ok = match chip::flash::install(flash, spec) {
        Ok(()) => true,
        Err(e) => {
            error!("flash layout: {e:?}; storage is read-only");
            false
        }
    };
    chip::ota::init(spec, kind);
    if chip::ota::boot_check(reset.consecutive_panics()) == chip::ota::BootCheck::Reverted {
        boot::reboot();
    }
    // The OTA mode: the hotspot instead of BLE, on the roles that have it in this image.
    let ota_mode = if ota_mode && !(cfg!(feature = "ota-ap") && board::ota_ap_role(kind)) {
        warn!("boot: OTA mode requested, but this image has no OTA hotspot; booting normally");
        false
    } else {
        ota_mode
    };
    // The wired link's peripheral, as the board's spec says.
    let wired_hw = wired_hw::<B>(usb, uart0, uart0_pins, sw_int2);
    // Repeated unclean boots: the fault console instead of the mesh.
    if should_enter_fault_console(reset.consecutive_panics(), Ro::HAS_EXT) {
        if let Some(hw) = wired_hw {
            wired::start(
                spawner,
                hw,
                UsbMode::Console,
                Ro::KIND == RoleKind::Companion,
            );
        }
        fault_console(wdt::start(timg1), layout_ok, false).await;
    }

    // (3) The wired link in the role's mode. The watchdog runs from here on: the boot steps feed
    // it until the board task takes it over, gated on the mesh loop.
    if let Some(hw) = wired_hw {
        wired::start(
            spawner,
            hw,
            link_mode(kind),
            Ro::KIND == RoleKind::Companion,
        );
    }
    let mut dog = wdt::start(timg1);
    // `fault-test` (bench only): panic until the fault console runs, to test it on hardware.
    #[cfg(feature = "fault-test")]
    if reset.consecutive_panics() < panic_limit(Ro::HAS_EXT) {
        Timer::after_millis(500).await;
        panic!("fault test");
    }
    // WARN for the same reason as the boot line: why the node restarted is field diagnostics.
    warn!("reset: {}", reset_text(&reset).as_str());
    info!(
        "heap: {} bytes free, {} used",
        esp_alloc::HEAP.free(),
        esp_alloc::HEAP.used()
    );
    #[cfg(feature = "coex-spike")]
    spike::heap_log("boot");

    // (4) Entropy: keys only after the source is confirmed. A missing or stuck source records
    // its own cause before the abort.
    em_app::set_fault_hook(|| boot::record_and_reset(PanicSource::Rng));
    RNG.install(EspEntropy::new(rng, adc1));
    let mut id_rng = match RNG.confirm() {
        Ok(r) => r,
        Err(e) => {
            error!("entropy source rejected: {e:?}");
            fault_console(dog, layout_ok, link_mode(kind) == UsbMode::Companion).await;
        }
    };
    feed(&mut dog);
    let mut jitter = RNG.rng();
    // The KISS modem hands its RNG output to the host (GET_RANDOM): health-tested fills only.
    let mut tested = RNG.tested_rng();

    // (5) The store (on the flash windows installed in step 2).
    let (mut store, report) = Store::open(LfsRegion::new(), None::<NoExt>);
    info!("storage: {report}");
    // The T-Deck's card rollback counters, for the storage task.
    #[cfg(feature = "tdeck-ui")]
    tdeck::sd_task::load_counters(&mut store).await;
    // The apps the owner has allowed, for the UI task, and how loud they are.
    #[cfg(feature = "lua-apps")]
    {
        tdeck::app_shelf::load(&mut store).await;
        tdeck::app_volume::load(&mut store).await;
    }
    // The Bluetooth update gate from its retained word (first: nothing may run on the update
    // controller before it), the handheld's update URL and expected hash (`/handheld_ota`), and
    // the Bluetooth upload's port with the bonds trusted for updates (`/ble_ota_trust`), before
    // BLE starts.
    #[cfg(feature = "handheld-ota")]
    {
        handheld::ota::restore_ble_gate();
        handheld::ota::load_settings(&mut store).await;
        handheld::ble_ota::install(&mut store, spawner).await;
    }
    feed(&mut dog);

    // A factory reset whose bond erase did not finish: retry now, before BLE starts.
    let abort_marker = reset.panic.map(|m| m.source) == Some(PanicSource::BondErase);
    let pending = match embermesh::datastore::bond_erase_pending(&mut store).await {
        Ok(p) => Some(p),
        Err(e) => {
            warn!("bond-erase marker unreadable: {e}");
            None
        }
    };
    if pure::bond_erase::retry_needed(abort_marker, pending) {
        match chip::flash::erase_bond_region() {
            Ok(()) => {
                info!("boot: unfinished bond erase redone");
                if let Err(e) = embermesh::datastore::clear_bond_erase_pending(&mut store).await {
                    warn!("bond-erase marker not cleared: {e}");
                }
            }
            // The layout check failed: the window cannot be erased now. The marker stays set,
            // so the erase is retried on a boot where the layout is valid.
            Err(FlashFault::ReadOnly) => {
                warn!("bond region not erased: flash layout mismatch, old bonds may remain")
            }
            Err(e) => {
                error!("bond region still cannot be erased: {e:?}");
                boot::record_and_reset(PanicSource::BondErase);
            }
        }
    }

    feed(&mut dog);

    // The early turn of the role's extension. The OTA mode goes without it: `start ota` must open
    // the hotspot on a node whose extension crashes, and that start carries no count.
    if Ro::HAS_EXT {
        let start = if ota_mode {
            Start::UPDATE
        } else {
            Start::after(reset.consecutive_panics())
        };
        early_boot(driver, &mut store, start).await;
        feed(&mut dog);
    }

    // (6) The radio: pins to chip, service and port; the role talks to the port.
    #[cfg(not(feature = "tdeck-ui"))]
    let (service, port) = radio::build(lora, spec.lora, const { default_tx_dbm(&B::SPEC) });
    #[cfg(feature = "tdeck-ui")]
    let (service, port) =
        radio::build(lora, spec.lora, const { default_tx_dbm(&B::SPEC) }, dma_ch0);
    // The T-Deck's display task: the bus exists now, so the boot splash can come up while the
    // role boots.
    #[cfg(feature = "tdeck-ui")]
    tdeck::start_display(spawner);
    let ctl = port.control();
    let hooks_ctl = port.control();
    // Companions keep frames that failed only their payload CRC (compiled out elsewhere).
    em_app::mesh_task::attach_damaged_slot::<Ro>(&ctl);
    install_port(port);
    let mut radio_ctl = RadioCtlAdapter::new(ctl, spec.lora);

    let mut esp_board = EspBoard::new(spec, reset_text(&reset), kind, ota_mode);
    // The T-Deck's System info shows the same reset text as `get pwrmgt.bootreason`.
    #[cfg(feature = "tdeck-ui")]
    tdeck::sysinfo::set_reset_reason(<EspBoard as embermesh::board::Board>::reset_reason(
        &esp_board,
    ));
    let shutdown = match embermesh::datastore::take_shutdown_reason(&mut store).await {
        Ok(code) => code,
        Err(e) => {
            warn!("shutdown reason unreadable: {e}");
            embermesh::datastore::SHUTDOWN_NONE
        }
    };
    // While a node hibernates, the retained block keeps the reason instead of the file.
    #[cfg(feature = "low-battery")]
    let was_hibernating = was_hibernating(shutdown, retained::take_hibernating());
    // A build without the mode clears the mark too: it must not wait for a later image that has it.
    #[cfg(not(feature = "low-battery"))]
    retained::take_hibernating();
    #[cfg(feature = "low-battery")]
    let shutdown = if was_hibernating {
        embermesh::datastore::SHUTDOWN_LOW_VOLTAGE
    } else {
        shutdown
    };
    let shutdown = embermesh::datastore::shutdown_reason_str(shutdown);
    info!("last shutdown: {shutdown}");
    esp_board.set_shutdown_reason(shutdown);
    // The T-Deck's GPS receiver: the roles reach it through the board (its task starts below).
    #[cfg(feature = "tdeck-ui")]
    if tdeck::gps::wired() && Ro::KIND != RoleKind::KissModem {
        esp_board.set_gps();
    }

    // (7) The wall clock, restored from the retained block if it is intact.
    let ms = EmbassyMillis;
    let mut wall = WallClock::with_sink(
        EmbassyMillis,
        RetainedSink {
            store: retained::set,
        },
        0,
    );
    // A reset in the middle of a backward slew resumes it (the lead was kept with the clock).
    let clock_restored = em_app::clock::restore_slew(
        &mut wall,
        retained::load_words(),
        retained::load_lead_word(),
        BUILD_EPOCH,
    );
    if let Some(r) = clock_restored {
        info!("clock restored from retained RAM: {}", r.shown);
    }

    // The T-Deck's splash comes up before the role boots (bounded wait, see `tdeck::first_frame`).
    #[cfg(feature = "tdeck-ui")]
    {
        tdeck::first_frame().await;
        feed(&mut dog);
    }

    // (8) The role boots in place.
    #[cfg(not(any(
        feature = "coex-spike",
        all(
            feature = "tdeck-ui",
            any(feature = "verbose-logs", feature = "sd-bench")
        )
    )))]
    let mut console = UsbConsole(&USB);
    // The T-Deck's dev and bench builds: `sd ...` storage commands in front of the CLI.
    #[cfg(all(
        feature = "tdeck-ui",
        any(feature = "verbose-logs", feature = "sd-bench")
    ))]
    let mut console = tdeck::sd_console::SdConsole::new(UsbConsole(&USB));
    // coex-spike: the observer's uplink commands in front of the companion's CLI.
    #[cfg(feature = "coex-spike")]
    let mut console = spike::SpikeConsole::new(UsbConsole(&USB), kind == RoleKind::Companion);
    let cfg = BootCfg {
        firmware_version: FIRMWARE_VERSION,
        build_date: BUILD_DATE,
        manufacturer: spec.manufacturer,
        build: build_defaults(&B::SPEC, kind),
        cli_caps: cli_caps(kind, &B::SPEC),
        build_epoch: BUILD_EPOCH,
        adv_blob_slots: store.adv_blob_slots(),
    };
    let mut io = MeshIo {
        ms: &ms,
        wall: &mut wall,
        rng: if kind == RoleKind::KissModem {
            &mut tested
        } else {
            &mut jitter
        },
        link: &mut link,
        console: &mut console,
        board: &mut esp_board,
        radio: &mut radio_ctl,
    };
    feed(&mut dog);
    // The broker slots this board can run (PSRAM detected or not), before the role loads its
    // broker settings: slots over the cap are never configured.
    if cfg!(feature = "wifi-station") {
        driver.role_mut().set_broker_cap(broker_limit());
    }
    if let Err(e) = boot_role(driver, &mut store, &cfg, &mut io, &mut id_rng).await {
        // A reset with a panic marker: after enough failures in a row the fault console runs.
        panic!("role boot failed: {e}");
    }
    feed(&mut dog);
    // A node whose identity key is the OTA key must never take updates (see `chip::ota`).
    chip::ota::check_identity(&driver.role().identity().pub_key);
    // The T-Deck's GPS: its settings come from the prefs the role just loaded, as on the nRF
    // boards (the task itself starts with the radio executor below).
    #[cfg(feature = "tdeck-ui")]
    let gps_hw = if tdeck::gps::wired() && Ro::KIND != RoleKind::KissModem {
        // The duty cycle, the first-fix window and the GPS guard (a server fences around its
        // configured position).
        embermesh::gps::apply_boot_prefs(
            &em_app::gps::GpsHandle,
            driver.role().prefs(),
            Ro::KIND != RoleKind::Companion,
        );
        tdeck::gps::take()
    } else {
        None
    };
    if let Some(r) = clock_restored {
        use meshcore::time::{MillisClock, RtcClock};
        // A GPS time that was not vouched for before the reset anchors nothing now either.
        let gps = io.board.gps();
        em_app::clock::trust_restored(driver.role_mut(), gps, r, io.wall.now(), ms.millis());
    }
    // coex-spike: the uplink settings for the companion's network side.
    #[cfg(feature = "coex-spike")]
    if Ro::KIND == RoleKind::Companion {
        spike::load_uplink(&mut store, &driver.role().identity().pub_key).await;
        feed(&mut dog);
    }

    // The battery divider's reading, on a board whose spec has one (`B::SPEC` is a constant, so
    // the other boards' images do not carry it); the KISS modem has no use for it.
    let battery = match (const { B::SPEC.battery }, battery) {
        (Some(bs), Some(hw)) if Ro::KIND != RoleKind::KissModem => {
            chip::battery::Reader::new(bs, hw)
        }
        _ => None,
    };
    // The low-battery mode of a server role: with a low battery the node sleeps here and restarts.
    // Before the WiFi and the radio, which draw the most. The feature keeps the code out of the images
    // of the other roles and of the boards without a battery reading.
    #[cfg(feature = "low-battery")]
    let (mut battery, mut parked) = (battery, parked);
    #[cfg(feature = "low-battery")]
    if matches!(
        Ro::KIND,
        RoleKind::Repeater | RoleKind::RoomServer | RoleKind::Sensor
    ) {
        let prefs = driver.role().prefs();
        let facts = pure::hibernate::Facts {
            on: prefs.lowbatt_on != 0,
            ota_mode,
            button: boot::woken_by_button(),
            was_hibernating,
        };
        let cells = cfg.cli_caps.battery_cells();
        if hibernate::must_sleep(spec, prefs, facts, cells, battery.as_mut()) {
            // Let the log line out before the USB goes away.
            Timer::after_millis(100).await;
            hibernate::sleep(spec, &mut parked, off_pin);
        }
        feed(&mut dog);
    }

    // The bridge transports (repeater only; the role's boot just sent the bridge's config), in a
    // normal boot only: the OTA mode's boot is for the upload, and the bridge does not run there.
    // The ESP-NOW one takes the WiFi and starts before the radio service, since the first WiFi
    // start masks interrupts for up to about 60 ms; in the OTA mode the WiFi goes to the hotspot.
    // The RS-232 one runs on the radio executor (below).
    let wifi = Some(wifi);
    #[cfg(feature = "espnow-bridge")]
    let wifi = match wifi {
        Some(w) if Ro::KIND == RoleKind::Repeater && !ota_mode => {
            bridge::espnow::start(spawner, w).await;
            feed(&mut dog);
            None
        }
        other => {
            if ota_mode {
                info!("bridge: espnow not started (OTA mode)");
            }
            other
        }
    };

    // (9) The radio service on the radio executor. On the T-Deck, only once the peripheral rail
    // has settled, and after the SD card was put into SPI mode so it ignores the radio's
    // traffic (the display task may have done it already); the input and the storage task start
    // right after it.
    #[cfg(feature = "tdeck-ui")]
    {
        tdeck::power_settled().await;
        tdeck::wake_card_once();
        feed(&mut dog);
    }
    let radio_spawner = radio::start_radio_executor(sw_int1);
    spawn!(radio_spawner, "the radio task", radio_task(service));
    #[cfg(feature = "tdeck-ui")]
    tdeck::start(spawner);
    // The T-Deck's GPS UART on the radio executor, as the RS-232 bridge's below (the UART's
    // 128-byte receive FIFO lasts about 33 ms at 38400 baud).
    #[cfg(feature = "tdeck-ui")]
    if let Some(hw) = gps_hw {
        spawn!(radio_spawner, "gps", tdeck::gps::gps_task(hw));
    }
    // The RS-232 bridge's UART on the radio executor: the main executor can stall for tens of
    // milliseconds (flash writes, the mesh step), longer than the UART's 128-byte receive FIFO
    // lasts at 115200 baud. Reading and deframing a chunk takes microseconds, so the radio
    // service does not feel it.
    #[cfg(feature = "rs232-bridge")]
    if Ro::KIND == RoleKind::Repeater && !ota_mode {
        match bridge_uart {
            Some(hw) => spawn!(
                radio_spawner,
                "bridge uart",
                bridge::uart::bridge_uart_task(hw)
            ),
            None => warn!("bridge: this board has no RS-232 UART"),
        }
    } else if Ro::KIND == RoleKind::Repeater {
        info!("bridge: rs232 not started (OTA mode)");
    }

    // (10) BLE, companion only, and never in the OTA mode (BLE and WiFi do not run together).
    // Failure leaves the companion on USB.
    #[cfg(feature = "dev-stats")]
    chip::entropy_probe::log("before BLE");
    let ble = if Ro::KIND == RoleKind::Companion && !ota_mode {
        start_ble(spawner, bt, driver.role().prefs(), spec.manufacturer)
    } else {
        None
    };
    #[cfg(feature = "dev-stats")]
    chip::entropy_probe::log("after the BLE controller start");
    #[cfg(feature = "coex-spike")]
    spike::heap_log("ble started");
    // (10) The OTA hotspot in the OTA mode. On a failure the node reboots to normal operation.
    #[cfg(any(not(feature = "ota-ap"), feature = "coex-spike-sta-ota"))]
    let _ = ota_key_seed;
    #[cfg(all(feature = "ota-ap", not(feature = "coex-spike-sta-ota")))]
    let wifi = match wifi {
        Some(w) if ota_mode => {
            start_ota_ap(spawner, w, spec, kind, driver.role().prefs(), ota_key_seed);
            feed(&mut dog);
            None
        }
        other => other,
    };
    // (10) The companion's WiFi station and TCP port, after BLE (the coexistence wants BLE up
    // first), with `wifi.enabled` on and an SSID set; never in the OTA mode, which took the WiFi
    // above. A failure leaves the companion on BLE and USB.
    #[cfg(feature = "companion-wifi")]
    let wifi = match wifi {
        Some(w) if Ro::KIND == RoleKind::Companion => {
            let p = driver.role().prefs();
            if net::wifi::companion_station_wanted(p.wifi_enabled, &p.wifi_ssid, ota_mode) {
                start_companion_wifi(spawner, w, p);
                feed(&mut dog);
                None
            } else {
                info!("wifi: station off (wifi.enabled 0 or no SSID)");
                Some(w)
            }
        }
        other => other,
    };
    // (10) The handheld's WiFi (feature `handheld-ota`): handed to its manager, which starts
    // nothing until something asks for the WiFi (never in the OTA mode, which took it above).
    // The station uses the `wifi.ssid` and `wifi.pwd` read now (as upstream, they apply at the
    // next boot).
    #[cfg(feature = "handheld-ota")]
    let wifi = match wifi {
        Some(w) if Ro::KIND == RoleKind::Companion => {
            let p = driver.role().prefs();
            handheld::wifi::install(w, &p.wifi_ssid, &p.wifi_pwd);
            handheld::ota::note_wifi_prefs(&p.wifi_ssid, &p.wifi_pwd);
            None
        }
        other => other,
    };
    // coex-spike: `coex-spike-sta-ota` has no hotspot, so no OTA mode (`ota_mode` is false).
    // (10) The broker uplink, on its own thread: on the observer always, on the repeater and
    // room server when `uplink.enable` is on (read at boot, applied at the next reboot), and on
    // the coex-spike companion. Never in the OTA mode, which took the WiFi above, so the stack
    // starts once per boot either way. Failure leaves the node running without it.
    #[cfg(feature = "wifi-station")]
    if let Some(wifi) = wifi.filter(|_| net_wanted(Ro::KIND, driver.role().uplink_enabled())) {
        board::note_station_on();
        start_net(net::NetParts { wifi, sha, rsa }, spec, kind);
        feed(&mut dog);
    } else if net_wanted(Ro::KIND, true) {
        let why = if ota_mode { "OTA mode" } else { "uplink off" };
        info!("net: no uplink this boot ({why})");
    }
    // coex-spike: the heap at each stage of the links.
    #[cfg(feature = "coex-spike")]
    if Ro::KIND == RoleKind::Companion {
        spike::heap_log("net started");
        spawn!(spawner, "coex monitor", spike::monitor_task());
    }
    #[cfg(not(feature = "wifi-station"))]
    let _ = (wifi, sha, rsa);

    // (11) The board task and the LED task. `leds_disabled` keeps the LEDs dark from boot.
    board::LEDS_OFF.store(
        driver.role().prefs().leds_disabled != 0,
        core::sync::atomic::Ordering::Relaxed,
    );
    feed(&mut dog);
    spawn!(spawner, "board", board_task(dog));
    // Light sleep: the OTA mode keeps the chip awake, and the user button (the board's wake
    // button, if it has one) opens the awake window again.
    #[cfg(feature = "light-sleep")]
    if light_sleep_role(Ro::KIND) {
        power::set_maintenance(ota_mode);
        if let Some(pin) = wake {
            spawn!(spawner, "button", power::button_task(pin));
        }
    }
    #[cfg(not(feature = "light-sleep"))]
    let _ = wake;
    // The battery divider's periodic reading.
    if const { B::SPEC.battery.is_some() }
        && let Some(reader) = battery
    {
        spawn!(spawner, "battery", chip::battery::battery_task(reader));
    }
    // The power chip's battery reading, if `BoardDef::take` found one; not for the KISS modem, as
    // above.
    #[cfg(feature = "axp2101")]
    if chip::pmu::found() && Ro::KIND != RoleKind::KissModem {
        spawn!(spawner, "pmu", chip::pmu::battery_task());
    }
    // The PA fan, on a board whose spec has one, in every role: the KISS modem transmits too.
    // The stored settings reach it from the mesh loop (`Hooks::after_step`); until then it runs
    // in auto with the default thresholds.
    #[cfg(feature = "pa-fan")]
    if let Some(ntc) = const { B::SPEC.fan }
        && let Some(hw) = fan
    {
        spawn!(spawner, "fan", fan::fan_task(ntc, hw));
    }
    // The KISS modem keeps every LED dark (they were parked off by `BoardDef::take`).
    if Ro::KIND != RoleKind::KissModem {
        spawn!(spawner, "led", board::led_task(leds));
    }

    // (12) The mesh loop.
    let mut hooks = Hooks {
        spec,
        radio: hooks_ctl,
        ble,
        parked,
        off_pin,
        #[cfg(feature = "handheld-ota")]
        platform_file: None,
    };
    run_mesh(driver, &mut store, &mut io, &mut hooks).await
}

/// The wired link's peripheral for `B`'s board: UART0 on the board's pins for a board behind a
/// USB-to-UART bridge, otherwise the USB-Serial-JTAG. `B::SPEC` is a constant here, so an image
/// carries only its own board's link code. A board that names UART0 without handing over its
/// pins (a board-module bug) gets no wired link, logged; the USB-Serial-JTAG is not a fallback
/// there, as nothing says the chip's USB pins reach a connector on such a board.
fn wired_hw<B: BoardDef>(
    usb: esp_hal::peripherals::USB_DEVICE<'static>,
    uart0: esp_hal::peripherals::UART0<'static>,
    pins: Option<board::Uart0Pins>,
    sw: Option<esp_hal::peripherals::FROM_CPU_INTR2<'static>>,
) -> Option<wired::WiredHw> {
    match B::SPEC.wired {
        board::WiredKind::UsbJtag => Some(wired::WiredHw::UsbJtag(usb)),
        board::WiredKind::Uart0 { baud } => match (pins, sw) {
            (Some(pins), Some(sw)) => Some(wired::WiredHw::Uart0 {
                uart: uart0,
                pins,
                baud,
                sw,
            }),
            _ => {
                error!("wired: UART0 named but not handed over; no wired link");
                None
            }
        },
    }
}

/// Starts BLE; the shared BLE state on success.
/// `model` is the board name the Device Information Service reports.
fn start_ble(
    spawner: Spawner,
    bt: BT<'static>,
    prefs: &NodePrefs,
    model: &'static str,
) -> Option<&'static BleShared> {
    let params: BleParams = ble_params(prefs);
    // `ble_off` keeps BLE silent from boot.
    #[cfg(not(feature = "coex-ble-off"))]
    BLE.set_enabled(prefs.ble_disabled == 0);
    #[cfg(feature = "coex-ble-off")]
    {
        BLE.set_enabled(false);
        info!("coex spike: BLE off (bench)");
    }
    match chip::ble::start(spawner, bt, &BLE, params, model) {
        Ok(()) => Some(&BLE),
        Err(e) => {
            error!("BLE start failed: {e:?}; BLE is off");
            None
        }
    }
}

/// Starts the companion's WiFi station and TCP port (see [`net::tcp_companion::start`]) with
/// the `wifi.ssid` and `wifi.pwd` of `prefs`. Logs the outcome; BLE and USB carry on either way.
#[cfg(feature = "companion-wifi")]
fn start_companion_wifi(
    spawner: Spawner,
    wifi: esp_hal::peripherals::WIFI<'static>,
    prefs: &NodePrefs,
) {
    use meshcore::rng::Rng as _;
    // The stack's TCP sequence numbers and ports.
    let mut seed = [0u8; 8];
    RNG.rng().fill_bytes(&mut seed);
    match net::tcp_companion::start(
        spawner,
        wifi,
        &TCP,
        &prefs.wifi_ssid,
        &prefs.wifi_pwd,
        u64::from_le_bytes(seed),
    ) {
        Ok(()) => info!(
            "wifi: started, heap {} bytes free ({} internal)",
            esp_alloc::HEAP.free(),
            esp_alloc::HEAP.free_caps(esp_alloc::MemoryCapability::Internal.into())
        ),
        Err(e) => error!("wifi: {e}; the companion stays on BLE and USB"),
    }
}

/// The names the upload page shows for this image (the board and role a package must carry).
#[cfg(any(feature = "ota-ap", feature = "wifi-station"))]
fn page_names(spec: &BoardSpec, kind: RoleKind) -> net::ota_http::PageNames {
    net::ota_http::PageNames {
        board: spec.board_name,
        role: chip::ota::role_name(kind),
    }
}

/// Starts the OTA mode's network side: the access point (open, or WPA2 with the one-session key
/// derived from `key_seed` when `start ota` left one), its DHCP server and the upload page,
/// listening at once. When any of it fails (also when `ota.ap` is `password` and the seed was
/// lost: it never falls back to an open hotspot), the node reboots to normal operation as soon
/// as the mesh loop runs: without the upload page nothing else would end the OTA mode, and the
/// companion would stay without BLE. The key is never logged.
#[cfg(all(feature = "ota-ap", not(feature = "coex-spike-sta-ota")))]
fn start_ota_ap(
    spawner: Spawner,
    wifi: esp_hal::peripherals::WIFI<'static>,
    spec: &BoardSpec,
    kind: RoleKind,
    prefs: &NodePrefs,
    key_seed: Option<[u32; 3]>,
) {
    use meshcore::rng::Rng as _;
    use zeroize::Zeroize as _;
    let mut key = key_seed.map(net::softap::passphrase);
    let started = (|| {
        let auth = net::softap::ap_auth(prefs.ota_ap, key.as_ref().map(|k| &k[..]))
            .map_err(|e| error!("ota ap: not started: {e}"))?;
        // The stack's TCP sequence numbers and ports.
        let mut seed = [0u8; 8];
        RNG.rng().fill_bytes(&mut seed);
        let stack = net::softap::start_ap(spawner, wifi, u64::from_le_bytes(seed), auth)
            .map_err(|e| error!("ota ap: {e}"))?;
        net::ota_http::spawn_ota_http(spawner, stack, true, page_names(spec, kind))
            .map_err(|e| error!("ota http: {e}"))
    })();
    if let Some(k) = key.as_mut() {
        k.zeroize();
    }
    match started {
        Ok(()) => {
            net::ota_http::OTA.enable();
            info!(
                "ota: upload page at http://192.168.100.1/update, heap {} bytes free",
                esp_alloc::HEAP.free()
            );
        }
        Err(()) => {
            warn!("ota: no OTA this boot, rebooting to normal operation");
            net::ota_http::OTA.request_reboot();
        }
    }
}

/// Whether this boot starts the broker uplink: always on the observer; on the repeater and the
/// room server when `uplink_enabled` (the role's `uplink.enable`) and the image has WiFi
/// (feature `wifi`); never on the other roles.
pub fn net_wanted(kind: RoleKind, uplink_enabled: bool) -> bool {
    match kind {
        RoleKind::Observer => true,
        RoleKind::Repeater | RoleKind::RoomServer => {
            cfg!(feature = "wifi-station") && uplink_enabled
        }
        // coex-spike: the companion runs the uplink next to BLE.
        RoleKind::Companion => cfg!(feature = "coex-spike"),
        RoleKind::Sensor | RoleKind::KissModem => false,
    }
}

/// The broker slots this boot can run: [`pure::net_limits::SLOTS_WITH_PSRAM`] (6) with the
/// PSRAM in the heap, [`pure::net_limits::SLOTS_INTERNAL`] (2) without; 0 in an image without
/// the uplink (feature `wifi`). Valid after [`early_init`]. Slots from this number up never run:
/// the role refuses to enable them (`ERR broker limit <n>`).
pub fn broker_limit() -> usize {
    if cfg!(feature = "wifi-station") {
        pure::net_limits::broker_limit(chip::psram::psram_bytes(), embermesh::uplink::MAX_BROKERS)
    } else {
        0
    }
}

/// How many of the [`broker_limit`] slots may use TLS (TLS or secure WebSocket): all of them
/// with PSRAM, [`pure::net_limits::TLS_INTERNAL`] without (equal to the slot cap today).
pub fn tls_limit() -> usize {
    if cfg!(feature = "wifi-station") {
        pure::net_limits::tls_limit(chip::psram::psram_bytes(), embermesh::uplink::MAX_BROKERS)
    } else {
        0
    }
}

/// Starts the broker uplink on its own thread (see [`net::start`]): the WiFi station, TCP/IP,
/// TLS, one MQTT session per enabled slot up to [`broker_limit`], the clock task and the
/// upload page (closed until `start ota`) where the role updates over the station
/// ([`board::ota_sta_role`]): the observer, and the repeater and room server of the uplink
/// images, which have no hotspot. Logs the outcome; the mesh runs on either way.
#[cfg(feature = "wifi-station")]
fn start_net(parts: net::NetParts, spec: &BoardSpec, kind: RoleKind) {
    let page = board::ota_sta_role(kind).then(|| page_names(spec, kind));
    match net::start(parts, page) {
        Ok(()) => info!(
            "net: thread started, {} broker slot(s) ({} TLS), heap {} bytes free ({} internal)",
            broker_limit(),
            tls_limit(),
            esp_alloc::HEAP.free(),
            net::internal_free()
        ),
        Err(e) => error!("net: {e}; no uplink"),
    }
}

/// Declares the firmware entry point of a binary: `firmware!(BoardType, Companion)`, `Repeater`,
/// `RoomServer`, `Sensor`, `Kiss` or `Observer` (needs feature `wifi`).
///
/// Emits the ESP-IDF app descriptor (the bootloader checks it), the heap, the role static
/// (zero-initialised, in `.bss.em_role`: a blank with a byte that is not zero fails the build),
/// the executor and the main task. With feature `wifi` the repeater and room server carry the broker uplink.
///
/// `firmware!(BoardType, Repeater, MyExt, MyExt::blank())` links an extension into the repeater: a
/// type that implements `embermesh::extension::RepeaterExt`, and a constant expression for its
/// blank. All bytes of the blank must be zero. The extension lives inside the role's static. `docs/extensions.md`
/// says what the workspace of such a binary needs.
#[macro_export]
macro_rules! firmware {
    ($board:ty, Companion) => {
        $crate::__firmware!(
            $board,
            $crate::CompanionRoleT,
            <$crate::CompanionRoleT>::blank($crate::PortRadio),
            $crate::RoleKind::Companion,
            $crate::companion_link(),
            // BLE controller allocations come from the heap: 72 KiB on top of the reclaimed
            // RAM (35.8 KB in use with BLE up on hardware). With `ota` the WiFi driver's static
            // buffers are linked in as well, and the images that keep the role in internal RAM
            // (Heltec V3, Heltec V4, T-Beam Supreme) get the 64 KiB of reclaimed RAM only: what
            // is left is the main stack, about 45 KB. Checking and saving the heard adverts takes
            // 28 to 30 KB of it, and an interrupt up to 4 KB more, so do not add a heap here: with
            // 16 KiB more the stack was 28.7 KB and overran. `cargo xtask build` fails under
            // 40 KiB. Of the 64 KiB about 31 KB stay free with BLE under load and 8.3 KB during an
            // upload through the hotspot, which never runs next to BLE (measured on a XIAO ESP32-S3
            // built this way; the hotspot's buffers are in `net::softap`). With `companion-wifi` the role moves to the PSRAM, which frees
            // the internal RAM for BLE and the WiFi station together: 80 KiB more, as the
            // coexistence trial ran. The T-Deck (`tdeck-ui`) adds none: its role is on the PSRAM,
            // so BLE (32 KiB in use, 34 KiB at the boot peak, measured) is the only user of the
            // 64 KiB of reclaimed RAM, and the 72 KiB it would take stay in the main stack's
            // free space for the WiFi station to take later.
            {
                #[cfg(not(any(feature = "ota", feature = "tdeck-ui")))]
                $crate::reexport::esp_alloc::heap_allocator!(size: 72 * 1024);
                #[cfg(feature = "companion-wifi")]
                $crate::reexport::esp_alloc::heap_allocator!(size: 80 * 1024);
                // The T-Deck with its on-demand WiFi (`handheld-ota`): the companion WiFi's
                // 80 KiB, for the WiFi driver and the network thread next to BLE. It comes out
                // of the main stack's free space (measured before: 28 KB high water, about
                // 203 KB never touched).
                #[cfg(feature = "handheld-ota")]
                $crate::reexport::esp_alloc::heap_allocator!(size: 80 * 1024);
                // coex-spike: the role on the PSRAM leaves room for BLE and WiFi together.
                #[cfg(feature = "coex-spike")]
                $crate::reexport::esp_alloc::heap_allocator!(
                    size: $crate::spike::COMPANION_EXTRA_HEAP
                );
            }
        );
    };
    ($board:ty, Repeater) => {
        $crate::__firmware!(
            $board,
            $crate::RepeaterRoleT,
            $crate::blank_repeater(),
            $crate::RoleKind::Repeater,
            $crate::NullLink,
            // With `ota`, the WiFi driver of the OTA mode allocates from the heap (about
            // 49 KB with the hotspot up): 48 KiB on top of the reclaimed RAM. With `wifi` (the
            // broker uplink): 88 KiB, for the WiFi driver (50 to 80 KiB) and the network
            // thread's 16 KiB stack, which stay in internal RAM; the sessions' TLS state and
            // buffers go to the PSRAM. Less than the observer's 112 KiB because the role and
            // its uplink statics are larger: more would leave the main stack under 32 KiB.
            {
                #[cfg(feature = "wifi-station")]
                $crate::reexport::esp_alloc::heap_allocator!(size: 88 * 1024);
                #[cfg(all(feature = "ota", not(feature = "wifi-station")))]
                $crate::reexport::esp_alloc::heap_allocator!(size: 48 * 1024);
            }
        );
    };
    ($board:ty, Repeater, $ext:ty, $blank:expr) => {
        $crate::__firmware!(
            $board,
            $crate::RepeaterExtRoleT<$ext>,
            $crate::blank_repeater_ext::<$ext>($blank),
            $crate::RoleKind::Repeater,
            $crate::NullLink,
            {
                $crate::__repeater_ext_heap!();
            }
        );
    };
    ($board:ty, RoomServer) => {
        $crate::__firmware!(
            $board,
            $crate::RoomServerRoleT,
            $crate::blank_room_server(),
            $crate::RoleKind::RoomServer,
            $crate::NullLink,
            // As the repeater.
            {
                #[cfg(feature = "wifi-station")]
                $crate::reexport::esp_alloc::heap_allocator!(size: 88 * 1024);
                #[cfg(all(feature = "ota", not(feature = "wifi-station")))]
                $crate::reexport::esp_alloc::heap_allocator!(size: 48 * 1024);
            }
        );
    };
    ($board:ty, Sensor) => {
        $crate::__firmware!(
            $board,
            $crate::SensorRoleT,
            <$crate::SensorRoleT>::blank($crate::PortRadio),
            $crate::RoleKind::Sensor,
            $crate::NullLink,
            {}
        );
    };
    ($board:ty, Kiss) => {
        $crate::__firmware!(
            $board,
            $crate::KissRoleT,
            <$crate::KissRoleT>::blank($crate::PortRadio),
            $crate::RoleKind::KissModem,
            $crate::NullLink,
            {}
        );
    };
    ($board:ty, Observer) => {
        $crate::__firmware!(
            $board,
            $crate::ObserverRoleT,
            <$crate::ObserverRoleT>::blank($crate::PortRadio, $crate::StaticUplink),
            $crate::RoleKind::Observer,
            $crate::NullLink,
            // The WiFi driver and MbedTLS allocate from the heap: 112 KiB on top of the reclaimed
            // RAM (the WiFi driver takes 50 to 80 KiB, a TLS handshake 40 to 50 KiB more). With
            // the PSRAM (added first by `early_init`) the sessions' TLS state and buffers go
            // there and this stays for the WiFi driver and the network thread's stack.
            {
                $crate::reexport::esp_alloc::heap_allocator!(size: 112 * 1024);
            }
        );
    };
}

/// The shared body of [`firmware!`]. `$blank` is the role's blank value (`const`); `$extra_heap`
/// adds the role's heap on top of the 64 KiB of reclaimed bootloader RAM (`{}` for none).
#[doc(hidden)]
#[macro_export]
macro_rules! __firmware {
    ($board:ty, $role:ty, $blank:expr, $kind:expr, $link:expr, $extra_heap:block) => {
        // The T-Deck and Heltec images name the board in the app descriptor's project name
        // ([`project_name`], from the spec's marker): most share a partition table with another
        // board, so `cargo xtask flash` tells them apart by it (`em-flashrules`); the V3's marker
        // also refuses an image for another board on a V3 node. Feature
        // `tdeck-ui` builds the T-Deck companion alone: another board's binary, or another role,
        // built with it fails here.
        #[cfg(feature = "tdeck-ui")]
        const _: () = assert!(
            $crate::same_str(
                <$board as $crate::board::BoardDef>::SPEC.board_name,
                $crate::TDECK_BOARD_NAME
            ) && matches!($kind, $crate::RoleKind::Companion),
            "feature `tdeck-ui` builds only the LilyGo T-Deck companion: its app descriptor names \
             that board"
        );
        $crate::app_desc!($crate::project_name(
            &<$board as $crate::board::BoardDef>::SPEC,
            $kind
        ));

        // coex-spike, companion-wifi and tdeck-ui: the role is built on the heap (the PSRAM)
        // instead, see below.
        #[cfg(not(any(feature = "coex-spike", feature = "companion-wifi", feature = "tdeck-ui")))]
        #[unsafe(link_section = ".bss.em_role")]
        static ROLE: $crate::reexport::ConstStaticCell<$crate::Driver<$role>> =
            $crate::reexport::ConstStaticCell::new($crate::Driver::new($blank));

        #[::embassy_executor::task]
        async fn main_task(
            spawner: ::embassy_executor::Spawner,
            early: $crate::Early,
            role: &'static mut $crate::Driver<$role>,
        ) -> ! {
            $crate::run::<$board, $role, _>(spawner, early, role, $link).await
        }

        #[$crate::reexport::esp_hal::main]
        fn main() -> ! {
            static EXECUTOR: $crate::reexport::StaticCell<
                $crate::reexport::esp_rtos::embassy::Executor,
            > = $crate::reexport::StaticCell::new();
            // The heap's internal regions, added by `early_init` (after the PSRAM, if any): the
            // 64 KiB the second-stage bootloader used, reclaimed, then the role's extra heap.
            let mut early = $crate::early_init::<$board>($kind, <$role as $crate::Role>::HAS_EXT, || {
                $crate::reexport::esp_alloc::heap_allocator!(
                    #[$crate::reexport::esp_hal::ram(reclaimed)] size: 64 * 1024
                );
                // The T-Deck's System info leaves the role's heap array (a static in `.bss`) out
                // of its static RAM figure, as the heap rows report it.
                #[cfg(feature = "tdeck-ui")]
                let bss_heap = $crate::chip::sysmem::begin_bss_heap();
                $extra_heap;
                #[cfg(feature = "tdeck-ui")]
                $crate::chip::sysmem::end_bss_heap(bss_heap);
            });
            #[cfg(not(any(feature = "coex-spike", feature = "companion-wifi", feature = "tdeck-ui")))]
            let role = ROLE.take();
            // coex-spike and companion-wifi: internal RAM cannot hold the role next to BLE and
            // WiFi (tdeck-ui: next to BLE and the display strips), so it is built in place on the heap, whose first region is the PSRAM
            // (`early_init`). Without PSRAM the allocation fails and the boot panics (the fault
            // console after repeated panics). The feature is only built into the companion
            // image; any other binary built with it does the same.
            #[cfg(any(feature = "coex-spike", feature = "companion-wifi", feature = "tdeck-ui"))]
            let role = {
                use $crate::reexport::alloc::boxed::Box;
                const BLANK: $crate::Driver<$role> = $crate::Driver::new($blank);
                Box::leak(Box::write(Box::new_uninit(), BLANK))
            };
            $crate::start_scheduler_for(&mut early.chip, $kind);
            #[cfg(not(feature = "lua-apps"))]
            EXECUTOR
                .init($crate::reexport::esp_rtos::embassy::Executor::new())
                .run(|spawner| match main_task(spawner, early, role) {
                    Ok(token) => spawner.spawn(token),
                    Err(_) => $crate::chip::boot::reboot(),
                });
            // The same, counting how long the main thread is busy.
            #[cfg(feature = "lua-apps")]
            EXECUTOR
                .init($crate::reexport::esp_rtos::embassy::Executor::new())
                .run_with_callbacks(
                    |spawner| match main_task(spawner, early, role) {
                        Ok(token) => spawner.spawn(token),
                        Err(_) => $crate::chip::boot::reboot(),
                    },
                    $crate::tdeck::main_load::Hooks,
                );
        }
    };
}

/// The CPU clock `early_init` sets: the chip's maximum (240 MHz), except on the T-Deck, whose
/// build picks it ([`tdeck::CPU_CLOCK`]). esp-hal sets the clock only at init. A constant, not a
/// function, so the other images compile exactly as before.
#[cfg(not(feature = "tdeck-ui"))]
const CPU_CLOCK: esp_hal::clock::CpuClock = esp_hal::clock::CpuClock::max();

/// The CPU clock `early_init` sets: the T-Deck build's choice ([`tdeck::CPU_CLOCK`]).
#[cfg(feature = "tdeck-ui")]
const CPU_CLOCK: esp_hal::clock::CpuClock = tdeck::CPU_CLOCK;

// The update bench puts input into the UI by itself, and an image with apps may ask there whether to send
// a message.
#[cfg(all(feature = "ota-bench", feature = "lua-apps"))]
compile_error!("features `ota-bench` and `lua-apps` do not go together");

// An image that never transmits is the Lua bench's only.
const _: () = assert!(
    !em_radio::TX_LOCKED || cfg!(feature = "lua-bench"),
    "em-radio's `tx-lock` is for `lua-bench` only"
);

//! EmberMesh firmware for the nRF52840 boards.
//!
//! The chip layer lives in [`chip`], the board descriptions in [`board`] and [`boards`]; one
//! binary per board and role calls [`firmware!`]. The feature `nrf52840` is the only `cfg`:
//! shared code branches on [`board::BoardSpec`] capabilities and on [`RoleKind`].
//!
//! # Boot order (Data flow)
//!
//! [`early_init`] runs before the executor starts: (1) the MPU stack guard, the HAL (HFCLK
//! internal, LFXO, time driver and GPIOTE at P2, UICR untouched), (2) the reset reason and the
//! unclean-boot marker, (3) [`board::BoardDef::take`] parks rails and LEDs, (4) the logger. Then
//! [`run`] on the thread executor, numbered as in the code (the numbers follow the design's
//! data flow, so (5) comes late): (6) the fault console after repeated unclean boots, (7) MPSL,
//! its task, the HFXO and USB, (8) the entropy source and its confirmation, (9) the flash bridge
//! and the stores, then the early turn of an extension if the role has one, (10) the radio and the
//! first battery reading, (5) the retained wall clock,
//! (11) the role boot, (12) the radio service on the radio executor, (13) BLE (companion),
//! (14) the board task (battery, watchdog, healthy-run mark) and the LED task, (15) the mesh
//! loop.

#![no_std]
#![deny(unsafe_code)]

// Dependencies only some binaries (or only `cargo doc`) reach.
use embassy_futures as _;
use meshcore as _;

/// One debug trace line (feature `button-debug`: streamed on the second USB interface); compiled
/// out otherwise (the arguments are still type-checked, never evaluated).
macro_rules! btrace {
    ($($a:tt)*) => {{
        #[cfg(feature = "button-debug")]
        em_app::trace::line(format_args!($($a)*));
        #[cfg(not(feature = "button-debug"))]
        if false {
            $crate::trace_noop(format_args!($($a)*));
        }
    }};
}
pub(crate) use btrace;

/// The sink of [`btrace`] without the trace.
#[cfg(not(feature = "button-debug"))]
#[doc(hidden)]
pub fn trace_noop(_: core::fmt::Arguments<'_>) {}

pub mod board;
pub mod boards;
pub mod chip;
#[cfg(feature = "display")]
pub mod display;
#[cfg(feature = "hang-test")]
pub mod hang_test;
#[cfg(feature = "low-battery")]
pub mod hibernate;
#[cfg(feature = "nrf52840")]
pub mod maint;
#[cfg(feature = "dev-stats")]
mod power_stats;
pub mod pure;
#[cfg(feature = "nrf52840")]
pub mod wipe;

use em_app::ble::{BleParams, BleShared, ble_params};
use em_app::clock::MIN_VALID_TIME;
use em_app::fault::{BANNER, FaultCmd, FaultConsole, panic_limit, should_enter_fault_console};
use em_app::link::UsbMode;
use em_app::log::{LogRing, default_level, level_policy};
use em_app::storage::LfsStore;
use em_app::{
    EmbassyMillis, MeshHooks, MeshIo, RadioCtlAdapter, RetainedSink, RngCell, boot_role,
    early_boot, install_port, run_mesh,
};
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_nrf::Peri;
use embassy_nrf::gpio::Level;
use embassy_time::{Duration, Instant, Timer};
use embedded_storage::nor_flash::NorFlash;
use embermesh::cli::{CliCaps, DfuSupport, Role as CliRole};
use embermesh::clock::WallClock;
use embermesh::effects::RebootKind;
#[cfg(feature = "low-battery")]
use embermesh::ext::low_batt::was_hibernating;
use embermesh::extension::crash::Start;
use embermesh::link::CompanionLink;
use embermesh::prefs::{BuildDefaults, NodePrefs, RadioKind};
use embermesh::role::{BootCfg, BootInPlace, Halt, Persist, RoleInfo};
use log::{error, info, warn};
use static_cell::StaticCell;

use board::{BATTERY_PERIOD, BATTERY_REQUEST, BoardDef, BoardParts, BoardSpec, NrfBoard};
use chip::boot::ResetInfo;
use chip::flash::{FlashBridge, LfsRegion};
use chip::layout::{BOND_START, LFS_LEN, LFS_START};
use chip::radio::radio_task;
use chip::rng::{NrfEntropy, SdcRng};
use chip::saadc::BatterySampler;
use chip::wdt::Dog;
use chip::{ChipParts, FlashPeri, WdtPeri, boot, mpsl, mpu_guard, radio, retained, wdt};
use pure::erase::{Erased, Part};

pub use em_app::PortRadio;
pub use em_app::ble::BleLink;
pub use em_app::link::{MultiLink, UsbConsole, UsbLink};
pub use embermesh::link::NullLink;
pub use embermesh::role::{Driver, Role, RoleKind};
pub use embermesh::roles::companion::CompanionRole;
pub use embermesh::roles::kiss::KissRole;
pub use embermesh::roles::repeater::RepeaterRole;
pub use embermesh::roles::room::RoomServerRole;
pub use embermesh::roles::sensor::SensorRole;

/// Firmware version string reported by `ver`.
pub const FIRMWARE_VERSION: &str = embermesh::version::FIRMWARE_VERSION;

/// Build date in the `ver` format, for example `25 Nov 2026` (from `build.rs`).
pub const BUILD_DATE: &str = env!("EM_BUILD_DATE");

/// Build time in Unix seconds (`SOURCE_DATE_EPOCH`, else the build time; from `build.rs`).
pub const BUILD_EPOCH: u32 = parse_u32(env!("EM_BUILD_EPOCH"));

/// Parses a decimal `u32` at compile time.
pub(crate) const fn parse_u32(s: &str) -> u32 {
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

/// The companion role of the shipped binaries.
#[cfg(feature = "nrf52840")]
pub type CompanionRoleT = CompanionRole<PortRadio>;
/// The companion role of the nRF54L15 binaries: ZephCore's `CONFIG_ZEPHCORE_MAX_CONTACTS=450` for
/// this board, so a ZephCore contact list imports untruncated.
#[cfg(feature = "nrf54l15")]
pub type CompanionRoleT = CompanionRole<
    PortRadio,
    { 450 + meshcore::chat::MAX_ANON_CONTACTS },
    { embermesh::roles::companion::DEFAULT_MAX_CHANNELS },
>;
/// The repeater role of the shipped binaries.
#[cfg(not(feature = "rs232-bridge"))]
pub type RepeaterRoleT = RepeaterRole<PortRadio>;
/// The repeater role with the RS-232 bridge (feature `rs232-bridge`, the `repeater-bridge-rs232`
/// images): the bridge runs over the UART task of `chip::bridge_uart`.
#[cfg(feature = "rs232-bridge")]
pub type RepeaterRoleT = RepeaterRole<
    PortRadio,
    embermesh::uplink::addon::NoUplink,
    embermesh::bridge::Bridge<em_app::bridge::Rs232Port>,
>;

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
            !(X::PRESENT && cfg!(feature = "rs232-bridge")),
            "a repeater with an extension cannot have a bridge: build without `rs232-bridge`"
        );
    }
    RepeaterRole::with_extension(PortRadio, ext)
}

/// The blank repeater of [`firmware!`]: with feature `rs232-bridge` it holds the bridge (all
/// zero as well, so the role static stays in `.bss`).
#[doc(hidden)]
pub const fn blank_repeater() -> RepeaterRoleT {
    #[cfg(feature = "rs232-bridge")]
    {
        RepeaterRole::with_bridge(
            PortRadio,
            embermesh::bridge::Bridge::new(em_app::bridge::Rs232Port),
        )
    }
    #[cfg(not(feature = "rs232-bridge"))]
    {
        RepeaterRole::blank(PortRadio)
    }
}
/// The room server role of the shipped binaries.
pub type RoomServerRoleT = RoomServerRole<PortRadio>;
/// The sensor role of the shipped binaries.
pub type SensorRoleT = SensorRole<PortRadio>;
/// The KISS modem role of the shipped binaries.
pub type KissRoleT = KissRole<PortRadio>;
/// The stores: internal `/lfs` and the external `/ext` (XIAO companion).
pub type Store = LfsStore<LfsRegion, chip::ExtStore>;

/// The frame buffer is the size of the board's e-paper: 200x200 with feature `epd`, 192x176 with
/// `epd-192x176`.
#[cfg(feature = "epd")]
const fn epd_size_matches<B: BoardDef>() {
    if B::SPEC.display.is_some()
        && (B::EPD_SIZE.0 != pure::mono::WIDTH || B::EPD_SIZE.1 != pure::mono::HEIGHT)
    {
        panic!("this board's e-paper has another size: see the feature epd-192x176");
    }
}

/// A board with external flash needs the `qspi` feature: an image without it would boot with no
/// `/ext`, and the contacts there would look lost.
const fn ext_flash_needs_qspi<B: BoardDef>() {
    if !cfg!(feature = "qspi") && B::SPEC.ext_flash.is_some() {
        panic!("this board has external flash: build with the qspi feature");
    }
}

/// The USB port's shared state is `em_app::link::USB`.
pub use em_app::link::USB;

/// The log sink (a RAM ring, drained to USB where the role routes logs there).
pub static LOG: LogRing = LogRing::new();
/// BLE state shared with the mesh task (companion).
pub static BLE: BleShared = BleShared::new();
/// The hardware entropy source in its thread-mode cell.
static RNG: RngCell<NrfEntropy> = RngCell::new();

/// Re-exports the generated `main` of [`firmware!`] needs.
#[doc(hidden)]
pub mod reexport {
    pub use static_cell::{ConstStaticCell, StaticCell};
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
}

impl core::fmt::Debug for Early {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Early")
            .field("reset", &self.reset)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// Steps 1 to 4 of the boot: the MPU guard, the HAL, the reset reason, the board (rails and LEDs
/// parked), the logger. Call from `main` before the executor starts. `has_ext` is the role's
/// `Role::HAS_EXT`, for the boot log.
pub fn early_init<B: BoardDef>(kind: RoleKind, has_ext: bool) -> Early {
    // The radio driver is chosen by feature `lr2021` or `lr1110`, the wiring by the board: an image must have
    // both or neither, or it would panic in `radio::build_chip` at boot (or drive an LR2021 with
    // the SX126x driver). Checked when this function is instantiated for a board, so `cargo
    // build` of a mismatched image fails; `cargo check` and clippy do not instantiate it, so a
    // clippy run with `lr2021` still covers the SX126x bins.
    const {
        assert!(
            B::SPEC.lr2021.is_some() == cfg!(feature = "lr2021"),
            "the board's LR2021 wiring (`BoardSpec::lr2021`) and feature `lr2021` must match"
        );
        assert!(
            B::SPEC.lr1110.is_some() == cfg!(feature = "lr1110"),
            "the board's LR1110 wiring (`BoardSpec::lr1110`) and feature `lr1110` must match"
        );
    }
    mpu_guard::install();
    chip::soc::pre_init(&B::SPEC);
    let p = embassy_nrf::init(chip::irq::hal_config(&B::SPEC));
    chip::soc::post_init(&B::SPEC);
    chip::irq::init_priorities();
    let reset = boot::take_reset_info();
    let (board, chip) = B::take(p);
    // `verbose-logs`: a release image with the dev (DEBUG) level; cargo xtask then leaves out
    // `quiet-logs`, so the records are still compiled in.
    let level = if cfg!(feature = "verbose-logs") {
        level_policy(kind, false)
    } else {
        default_level(kind)
    };
    start_logger(level);
    info!(
        "{FIRMWARE_VERSION} ({BUILD_DATE}) {} on {}",
        role_label(kind),
        B::SPEC.manufacturer
    );
    chip::boot_banner();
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
    Early {
        board,
        chip,
        reset,
        kind,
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

/// The raw flash controller as the fault console's flash.
fn raw_flash(flash: Peri<'static, FlashPeri>) -> FaultFlash {
    FaultFlash::Raw(chip::raw_flash(flash))
}

/// Writes to the USB console, best effort.
fn out_write(out: &mut UsbConsole, data: &[u8]) {
    use embermesh::link::Console as _;
    out.write(data);
}

/// Lets the USB task drain what was just written before a reset.
async fn settle() {
    Timer::after_millis(100).await;
}

/// The flash the fault console erases with.
enum FaultFlash {
    /// The raw flash controller: MPSL is not running, so nothing else uses the radio or the flash.
    Raw(chip::RawFlash),
    /// The MPSL timeslot bridge ([`FlashBridge`] is installed): MPSL is running, and raw NVMC
    /// writes would stall the radio timing and trip its asserts.
    Bridge,
}

impl FaultFlash {
    /// Erases the page at `addr`.
    fn erase_page(&mut self, addr: u32) -> bool {
        match self {
            Self::Raw(n) => n.erase(addr, addr + pure::window::PAGE).is_ok(),
            Self::Bridge => FlashBridge::erase(addr, addr + pure::window::PAGE).is_ok(),
        }
    }
}

/// Erases the bond store and `/lfs` one page at a time, feeding the watchdog and yielding to the
/// USB task between pages (the whole range takes seconds; a blocking erase would starve both). A page
/// that fails does not keep the others from being erased.
async fn erase_all(flash: &mut FaultFlash, dog: &mut Option<Dog>) -> Erased {
    let mut done = Erased::default();
    for addr in (BOND_START..LFS_START + LFS_LEN).step_by(pure::window::PAGE as usize) {
        if !flash.erase_page(addr) {
            done.failed(if addr < LFS_START {
                Part::Bonds
            } else {
                Part::Lfs
            });
        }
        if let Some(d) = dog.as_mut() {
            d.feed();
        }
        embassy_futures::yield_now().await;
    }
    done
}

/// The fault console (Data flow step 6): after repeated panics the mesh does not start; a USB
/// console offers `reboot`, `dfu` and `erase`. The watchdog, if it runs (it survives a soft
/// reset), is fed here. `erase` clears the bond store and `/lfs` page by page, through the NVMC
/// when MPSL is not running and through the flash bridge when it is. `companion_usb` says the USB
/// task runs in companion mode, where input counts only after a text byte: the user is told.
async fn fault_console(flash: FaultFlash, wdt: Peri<'static, WdtPeri>, companion_usb: bool) -> ! {
    let mut flash = flash;
    let mut dog = wdt::start(wdt);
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
                    // ZephCore's nRF54 wording: there is no bootloader to enter.
                    Some(FaultCmd::Dfu) if matches!(chip::soc::DFU, DfuSupport::None) => {
                        out_write(
                            &mut out,
                            b"Err: no DFU bootloader on this chip - flash over SWD\r\n> ",
                        );
                    }
                    Some(FaultCmd::Dfu) => {
                        out_write(&mut out, b"entering the UF2 bootloader\r\n");
                        settle().await;
                        boot::reboot_to_bootloader();
                    }
                    Some(FaultCmd::Erase) => {
                        let done = erase_all(&mut flash, &mut dog).await;
                        // `/ext` (QSPI) is not formatted here: the console runs without the
                        // QSPI driver, and a 2 MB wipe is a long, watchdog-bound job.
                        out_write(&mut out, done.report().as_bytes());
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
/// An idle mesh loop wakes only every `MAX_SLEEP_MS`, and a check runs only every
/// `FEED_PERIOD`, so a check that finds no beat is normal; warn only once the loop has been
/// silent for longer than both plus a 5 s margin (the watchdog still resets at 30 s).
const SILENT_WARN: Duration =
    Duration::from_millis(em_app::mesh_task::MAX_SLEEP_MS as u64 + FEED_PERIOD.as_millis() + 5_000);
/// The mesh heartbeat must move without a gap longer than [`SILENT_WARN`] for this long before the
/// run counts as healthy and the unclean-boot marker is cleared.
const HEALTHY_AFTER: Duration = Duration::from_secs(60);
/// A requested battery reading is skipped if the last one is younger than this.
const BATTERY_MIN_AGE: Duration = Duration::from_secs(2);
/// How often a dev build logs the stack high-water mark.
#[cfg(feature = "dev-stats")]
const STATS_PERIOD: Duration = Duration::from_secs(60);

/// Battery readings (at boot, every 30 s, and on request) and the watchdog feed, which is gated
/// on the mesh heartbeat.
#[embassy_executor::task]
pub async fn board_task(
    mut sampler: Option<BatterySampler>,
    mut dog: Option<Dog>,
    radio: em_radio::RadioControl,
) -> ! {
    let mut last_sample = Instant::now();
    let mut last_fed = Instant::now();
    // The current silence episode was already reported; cleared by the next feed.
    let mut warned = false;
    let mut health = pure::health::HealthyRun::new(
        Instant::now().as_millis(),
        wdt::heartbeat(),
        SILENT_WARN.as_millis(),
        HEALTHY_AFTER.as_millis(),
    );
    #[cfg(feature = "dev-stats")]
    let mut last_stats = Instant::now();
    #[cfg(feature = "dev-stats")]
    let mut power = power_stats::PowerWindow::start();
    #[cfg(not(feature = "dev-stats"))]
    let _ = radio;
    loop {
        // Up to the next reading, so that two readings are never much more than their period
        // apart: the low-battery mode counts one every 31 s and must not count one twice.
        let mut wait = FEED_PERIOD;
        if sampler.is_some() {
            let left = BATTERY_PERIOD
                .as_ticks()
                .saturating_sub(last_sample.elapsed().as_ticks());
            wait = wait.min(Duration::from_ticks(left));
        }
        let requested = matches!(
            select(Timer::after(wait), BATTERY_REQUEST.wait()).await,
            Either::Second(())
        );
        if health.observe(Instant::now().as_millis(), wdt::heartbeat()) {
            boot::mark_healthy();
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
        let age = last_sample.elapsed();
        if let Some(s) = sampler.as_mut()
            && ((requested && age >= BATTERY_MIN_AGE) || age >= BATTERY_PERIOD)
        {
            last_sample = Instant::now();
            // A failed reading is no reading: the last one, kept, would count again as a new one.
            board::publish_battery_mv(s.sample_mv().await.unwrap_or(0));
        }
        #[cfg(feature = "dev-stats")]
        if last_stats.elapsed() >= STATS_PERIOD {
            last_stats = Instant::now();
            info!(
                "stack: {} of {} bytes used (high-water); log lines dropped: {}",
                mpu_guard::high_water_bytes(),
                mpu_guard::stack_bytes(),
                LOG.dropped()
            );
            info!("{}", power.line(&radio).as_str());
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
    /// The UI's snapshot clock and state (`display` feature).
    #[cfg(feature = "display")]
    ui: HooksUi,
}

/// What the hooks keep for the UI: when the next snapshot is due, the prefs view copied at that
/// time and the running message total the new-message edge is derived from.
#[cfg(feature = "display")]
struct HooksUi {
    next: Instant,
    ready: bool,
    view: display::PrefsView,
    last_total: u32,
}

impl MeshHooks for Hooks {
    fn after_step(&mut self, prefs: &NodePrefs, now_secs: u32, slew_lead_secs: u32) {
        wdt::beat();
        // Only a plausible time: an unset clock must not overwrite a valid retained one.
        if now_secs > MIN_VALID_TIME && retained::store(now_secs) {
            retained::store_lead(now_secs, slew_lead_secs);
        }
        if let Some(ble) = self.ble {
            ble.set_name(ble_params(prefs).name);
        }
        #[cfg(feature = "display")]
        {
            // Once a second, copy what the pages show from the prefs.
            let now = Instant::now();
            // A UI request (a toggle) publishes the result at once instead of at the next second.
            if display::take_refresh() || now >= self.ui.next {
                self.ui.next = now + Duration::from_secs(1);
                self.ui.view = display::PrefsView {
                    freq_khz: (prefs.freq * 1000.0 + 0.5) as u32,
                    bw_x10: (prefs.bw * 10.0 + 0.5) as u32,
                    sf: prefs.sf,
                    cr: prefs.cr,
                    tx_dbm: prefs.tx_power_dbm,
                    offgrid: embermesh::cli::offgrid::offgrid_active(prefs),
                    offgrid_avail: embermesh::cli::offgrid::nearest_offgrid_freq_khz(prefs.freq)
                        != 0,
                    pin: ble_params(prefs).passkey,
                    sync_word: em_app::radio_ctl::SYNC_WORD,
                    preamble: em_radio::timing::preamble_len_for_sf(prefs.sf),
                    tz_min: embermesh::prefs::tz_offset_minutes(prefs.tz_offset),
                    leds_hb: prefs.leds_hb_mode,
                    msg_wake_off: prefs.wake_on_msg == 0,
                };
                self.ui.ready = true;
            }
        }
    }

    /// A halt the UI asked for (BLE DFU, power off) or a bonded phone's buttonless DFU request:
    /// handed to the mesh loop, which records the shutdown reason and halts after the step's
    /// saves. The BLE task wakes the mesh task with its request, so the reboot follows at once.
    /// A UI power-off wins over a DFU request that arrives in the same step.
    fn take_halt(&mut self) -> Option<Halt> {
        let dfu = self.ble.is_some_and(BleShared::take_dfu_request);
        #[cfg(feature = "display")]
        match display::take_halt() {
            Some(true) => return Some(Halt::Reboot(RebootKind::BleOta)),
            Some(false) => return Some(Halt::PowerOff),
            None => {}
        }
        dfu.then_some(Halt::Reboot(RebootKind::BleOta))
    }

    /// The low-battery screen is drawn by the display task, which cannot run once `halt` blocks
    /// the executor: ask for it here and let the loop wait it out.
    fn announce_halt(&mut self, h: Halt) -> u32 {
        #[cfg(feature = "display")]
        if h.is_low_battery() {
            return display::show_low_battery();
        }
        let _ = h;
        0
    }

    #[cfg(feature = "display")]
    fn ui_due(&mut self) -> bool {
        core::mem::take(&mut self.ui.ready)
    }

    #[cfg(feature = "display")]
    fn on_ui(&mut self, snap: &embermesh::ui::UiSnap, rtc_now: u32) {
        display::publish(snap, rtc_now, self.ui.view, &mut self.ui.last_total);
    }

    fn on_storage_usage(&mut self, usage: embermesh::storage::StorageUsage) {
        board::cache_storage_usage(usage);
    }

    fn on_factory_reset(&mut self) {
        // The bonds go before the halt/reboot, with or without a BLE task. The BLE task is
        // still told, to drop a live link and clear the stack's copy.
        match chip::flash::erase_bond_region() {
            Ok(()) => info!("factory reset: bond region erased"),
            Err(e) => {
                // Rebooting with the old LTKs in flash would defeat the reset. Abort instead:
                // the handler marks the reset `bond erase` and the next boot retries the erase.
                error!("factory reset: bond region erase failed: {e:?}");
                chip::boot::record_and_reset(pure::panic_mark::PanicSource::BondErase);
            }
        }
        if let Some(ble) = self.ble {
            ble.request_factory_reset();
        }
    }

    fn halt(&mut self, h: Halt) -> ! {
        // The thread executor stops here; the USB task cannot drain, but the radio executor
        // (interrupt driven) can put the chip to sleep: wait for its acknowledgement.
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
            // WifiOta is ESP32-only: no nRF board asks for it.
            Halt::Reboot(RebootKind::Normal | RebootKind::WifiOta) => boot::reboot(),
            // A restart too: the boot check does the waiting. Only a server role asks for it.
            #[cfg(feature = "low-battery")]
            Halt::Hibernate => boot::reboot_to_hibernate(),
            #[cfg(not(feature = "low-battery"))]
            Halt::Hibernate => boot::reboot(),
            Halt::Reboot(RebootKind::Bootloader) => boot::reboot_to_bootloader(),
            Halt::Reboot(RebootKind::BleOta) => boot::reboot_to_ota(),
            Halt::PowerOff | Halt::LowBattery | Halt::LowBatteryNotified => self.power_off(),
        }
    }
}

impl Hooks {
    /// System OFF, in ZephCore's order (`zephcore_power_off`): the radio is already asleep and
    /// its NRESET held low (`halt` sent `radio.sleep()` first, so its duty cycle cannot keep
    /// cycling), then the GPS off, the board's rails off, the wait for the wake button to be
    /// released (the confirming press may still be down: DETECT would wake the chip at once),
    /// and System OFF with the button armed. GPIO levels persist in System OFF, so every rail
    /// still on would keep drawing.
    fn power_off(&mut self) -> ! {
        // Whatever the radio's sleep did, hold NRESET low: its duty cycle would otherwise keep
        // cycling in System OFF (ZephCore step 3).
        board::park_raw(self.spec.lora_nreset.0, self.spec.lora_nreset.1, Level::Low);
        #[cfg(feature = "gps")]
        chip::gps::shutdown();
        for &(port, pin, level) in self.spec.off_pins {
            board::park_raw(port, pin, level);
        }
        // A button on an NFC pin still in NFC mode is left out (`usable_wake_button`).
        let wake = board::usable_wake_button(self.spec);
        if let Some(w) = wake {
            boot::wait_released(w, 5000);
        }
        // `debug-awake`: stay on instead of System OFF, so a probe can attach after a
        // power-off test (SWD works in System ON idle on the nRF52). The mesh loop is gone and the
        // watchdog cannot be stopped, so it is reloaded here; the wait is a busy one, since
        // nothing is armed to wake a WFI before the watchdog would fire.
        #[cfg(feature = "debug-awake")]
        loop {
            wdt::kick();
            embassy_time::block_for(Duration::from_millis(500));
        }
        // `off-after-unplug` (bench only, for System OFF current measurement): with USB attached, wait for
        // the cable to be pulled, then 2 s more, so System OFF current can be read on battery.
        #[cfg(all(feature = "off-after-unplug", feature = "nrf52840"))]
        {
            while chip::soc::external_power() == Some(true) {
                wdt::kick();
                embassy_time::block_for(Duration::from_millis(200));
            }
            wdt::kick();
            embassy_time::block_for(Duration::from_millis(2000));
        }
        #[cfg(not(feature = "debug-awake"))]
        {
            // Once more, with interrupts off: the radio executor may have released it since. It
            // probes a dead chip for longer than `halt` and the wait for the button last.
            cortex_m::interrupt::disable();
            board::park_raw(self.spec.lora_nreset.0, self.spec.lora_nreset.1, Level::Low);
            boot::system_off(wake)
        }
    }
}

// --- the run ----------------------------------------------------------------------------------

/// The build-time values of `spec`'s board. The board's power ceiling bounds the prefs and
/// `set tx` (RAK3401 1 W: 22 dBm, the most ZephCore commands into its PA; the AB Labs LR2021
/// carrier: 17 dBm), and the default power never exceeds it; the radio adapter clamps to it
/// again. An LR2021 board accepts bandwidths up to 1000 kHz, as ZephCore's LR2021 builds.
fn build_defaults(spec: &BoardSpec) -> BuildDefaults {
    use em_radio::LoraChipKind;
    let lr2021 = spec.lora.chip == LoraChipKind::Lr2021;
    BuildDefaults {
        tx_power_dbm: pure::radio_limits::default_tx_power_dbm(
            spec.default_tx_dbm,
            spec.lora.max_power_dbm,
        ),
        max_tx_power_dbm: Some(spec.lora.max_power_dbm),
        bw_max_khz: pure::radio_limits::bw_max_khz(
            lr2021,
            em_radio::lr2021::BANDWIDTHS.iter().map(|&(hz, _)| hz),
        ),
        radio_kind: match spec.lora.chip {
            LoraChipKind::Lr2021 => RadioKind::Lr2021,
            LoraChipKind::Lr1110 => RadioKind::Lr1110,
            LoraChipKind::Sx1261 | LoraChipKind::Sx1262 | LoraChipKind::Sx1268 => RadioKind::Sx126x,
        },
        ..BuildDefaults::default()
    }
}

/// The CLI facts of this build.
fn cli_caps(kind: RoleKind, spec: &BoardSpec) -> CliCaps {
    let caps = CliCaps {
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
        dfu: chip::soc::DFU,
        pwrmgt: chip::soc::PWRMGT,
        radio_led: spec.radio_led,
        hb_led: spec.hb_led,
        battery_full_mv: spec.battery_full_mv,
        build: build_defaults(spec),
        ..CliCaps::repeater()
    };
    // The panel and the buzzer: without them `get buzzer` is `??: buzzer`.
    let mut caps =
        pure::cli_caps::with_display(caps, spec.display.as_ref().map(|d| d.buzzer.is_some()));
    // Only the UI task turns the screen on.
    caps.screen_wake &= cfg!(feature = "display");
    caps
}

/// Runs the firmware from step 5 of the boot on: never returns. `link` is the companion link
/// ([`NullLink`] for a repeater); `driver` is the role's blank in `.bss.em_role` (see
/// [`firmware!`]).
pub async fn run<B, Ro, L>(
    spawner: Spawner,
    early: Early,
    driver: &'static mut Driver<Ro>,
    mut link: L,
) -> !
where
    B: BoardDef,
    Ro: Role + RoleInfo + BootInPlace<Store> + Persist<Store>,
    L: CompanionLink,
{
    let Early {
        board,
        chip,
        reset,
        kind,
    } = early;
    let BoardParts {
        spec,
        lora,
        leds,
        battery,
        parked: _parked,
        #[cfg(feature = "display")]
        display,
        #[cfg(feature = "gps")]
        gps,
        #[cfg(feature = "rs232-bridge")]
        bridge_uart,
        #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
        env_i2c,
    } = board;
    const { ext_flash_needs_qspi::<B>() };
    #[cfg(feature = "epd")]
    const {
        epd_size_matches::<B>()
    };
    let ChipParts {
        mpsl: mpsl_parts,
        sdc: sdc_parts,
        flash,
        rng,
        wdt: wdt_p,
        saadc,
        wired,
        ext,
    } = chip;

    // (6) Repeated panics: the fault console instead of the mesh.
    if should_enter_fault_console(reset.consecutive_panics(), Ro::HAS_EXT) {
        chip::wired::start_degraded(spawner, wired, kind);
        fault_console(raw_flash(flash), wdt_p, false).await;
    }

    // (7) MPSL, its task, the USB power task (and with it the HFXO), USB.
    let mpsl = match mpsl::init(mpsl_parts) {
        Ok(m) => m,
        Err(e) => {
            error!("MPSL init failed: {e:?}");
            chip::wired::start_degraded(spawner, wired, kind);
            fault_console(raw_flash(flash), wdt_p, false).await;
        }
    };
    spawn!(spawner, "mpsl", mpsl::mpsl_task(mpsl));
    // The HFXO is requested only while VBUS is present (and for the GPS UART windows): the
    // USB power task owns that, see `chip::usbpower` and `chip::hfxo`.
    chip::wired::start(spawner, wired, mpsl, kind);
    info!(
        "{}",
        chip::soc::reset_text(reset.reason, reset.panic).as_str()
    );

    // (8) Entropy: keys only after the source is confirmed.
    // A missing or stuck entropy source records its own cause before the abort.
    em_app::set_fault_hook(|| chip::boot::record_and_reset(pure::panic_mark::PanicSource::Rng));
    RNG.install(NrfEntropy::new(rng));
    let mut id_rng = match RNG.confirm() {
        Ok(r) => r,
        Err(e) => {
            error!("entropy source rejected: {e:?}");
            // An nRF54L release companion (no `uart-companion`) never started its UART, so this
            // console cannot be reached there: only the reboot by hand or the watchdog get out.
            // A source that fails while filling (not at this check) aborts with the Rng marker
            // instead, and two of those reach the fault console of step 6, which always has
            // the UART.
            // MPSL is running: erase through the bridge, not the raw NVMC. The USB task already
            // runs in the role's mode (a companion's takes text only after a first text byte).
            FlashBridge::install(mpsl, flash);
            fault_console(
                FaultFlash::Bridge,
                wdt_p,
                usb_mode(kind) == UsbMode::Companion,
            )
            .await;
        }
    };
    let mut jitter = RNG.rng();
    // The KISS modem hands its RNG output to the host (GET_RANDOM): health-tested fills only.
    let mut tested = RNG.tested_rng();

    // (9) The flash bridge and the stores.
    FlashBridge::install(mpsl, flash);
    // `/ext` only for the companion (XIAO); a repeater puts the flash into deep power-down.
    let ext = chip::ext::open(ext, kind);
    let (mut store, report) = Store::open(LfsRegion::new(), ext);
    info!("storage: {report}");

    // A factory reset whose bond erase did not finish: the abort marker of the last run (volatile,
    // lost on a power cut) or the erase-pending file in /lfs (written before the erase). Retry
    // now, before BLE starts. Failing again aborts again, and enough aborts in a row reach the
    // fault console and its `erase`, which clears the bonds and /lfs (the file with it).
    let abort_marker =
        reset.panic.map(|m| m.source) == Some(pure::panic_mark::PanicSource::BondErase);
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
            Err(e) => {
                error!("bond region still cannot be erased: {e:?}");
                chip::boot::record_and_reset(pure::panic_mark::PanicSource::BondErase);
            }
        }
    }

    // The early turn of the role's extension. It runs its own code, before the board task feeds
    // the watchdog. A start that hangs in it must end in a reset, which counts as an unclean one:
    // after a power-on nothing else would end it. So the watchdog starts here, and below for the
    // other roles.
    if Ro::HAS_EXT {
        wdt::start_ahead(&wdt_p);
        let start = Start::after(reset.consecutive_panics());
        early_boot(driver, &mut store, start).await;
        wdt::kick();
    }

    // (10) The radio: pins to chip, service and port; the role talks to the port.
    let (service, port) = radio::build(lora, spec);
    let ctl = port.control();
    let hooks_ctl = port.control();
    let stats_ctl = port.control();
    // Companions keep frames that failed only their payload CRC (compiled out elsewhere).
    em_app::mesh_task::attach_damaged_slot::<Ro>(&ctl);
    install_port(port);
    let mut radio_ctl = RadioCtlAdapter::new(ctl, spec.lora);

    // The battery: first reading before the role boots (`get pwrmgt.bootmv`).
    let mut nrf_board = NrfBoard::new(spec, chip::soc::reset_text(reset.reason, reset.panic));
    // The bootloader's version, scanned from flash once (nRF52 only; `None` on the nRF54L15). The
    // KISS modem has no CLI to show it, so it skips the scan.
    if Ro::KIND != RoleKind::KissModem {
        nrf_board.set_bootloader_version(chip::soc::bootloader_version());
    }
    #[cfg(feature = "gps")]
    if gps.is_some() && Ro::KIND != RoleKind::KissModem {
        nrf_board.set_gps();
    }
    // Why the last run powered off: read once (the marker is removed), shown by `get
    // pwrmgt.bootreason`.
    let shutdown = match embermesh::datastore::take_shutdown_reason(&mut store).await {
        Ok(code) => code,
        Err(e) => {
            warn!("shutdown reason unreadable: {e}");
            embermesh::datastore::SHUTDOWN_NONE
        }
    };
    #[cfg(feature = "low-battery")]
    let was_hibernating = was_hibernating(shutdown, reset.hibernating);
    #[cfg(feature = "low-battery")]
    let shutdown = if was_hibernating {
        embermesh::datastore::SHUTDOWN_LOW_VOLTAGE
    } else {
        shutdown
    };
    let shutdown = embermesh::datastore::shutdown_reason_str(shutdown);
    info!("last shutdown: {shutdown}");
    nrf_board.set_shutdown_reason(shutdown);
    let sampler = match battery {
        Some(hw) => {
            let mut s = BatterySampler::new(saadc, hw).await;
            if let Some(mv) = s.sample_mv().await {
                board::publish_battery_mv(mv);
                nrf_board.set_boot_voltage(mv);
                info!("battery: {mv} mV at boot");
            }
            Some(s)
        }
        None => None,
    };

    // (5) The wall clock, restored from the retained block if it is intact.
    let ms = EmbassyMillis;
    let mut wall = WallClock::with_sink(
        EmbassyMillis,
        RetainedSink {
            store: retained::set,
        },
        0,
    );
    // A clock that survived a warm reset is a trusted anchor for the servers' replay floor.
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

    // (11) The role boots in place.
    #[cfg(feature = "hang-test")]
    let mut console = hang_test::HangConsole::new(UsbConsole(&USB));
    #[cfg(not(feature = "hang-test"))]
    let mut console = UsbConsole(&USB);
    let cfg = BootCfg {
        firmware_version: FIRMWARE_VERSION,
        build_date: BUILD_DATE,
        manufacturer: spec.manufacturer,
        build: build_defaults(spec),
        cli_caps: cli_caps(kind, spec),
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
        board: &mut nrf_board,
        radio: &mut radio_ctl,
    };
    if let Err(e) = boot_role(driver, &mut store, &cfg, &mut io, &mut id_rng).await {
        // A reset with a panic marker: after enough failures in a row the fault console runs
        // (step 6) and `erase` becomes available.
        panic!("role boot failed: {e}");
    }
    if let Some(r) = clock_restored {
        use meshcore::time::{MillisClock, RtcClock};
        // A GPS time that was not vouched for before the reset anchors nothing now either.
        let gps = io.board.gps();
        em_app::clock::trust_restored(driver.role_mut(), gps, r, io.wall.now(), ms.millis());
    }

    // The low-battery mode of a server role: with a low battery the node waits here and restarts.
    // The feature keeps the code of the wait out of the other images: the state machine of this
    // function has it even where the role rules it out.
    #[cfg(feature = "low-battery")]
    let mut sampler = sampler;
    #[cfg(feature = "low-battery")]
    if matches!(
        Ro::KIND,
        RoleKind::Repeater | RoleKind::RoomServer | RoleKind::Sensor
    ) {
        hibernate::boot_check(
            spec,
            driver.role().prefs(),
            hibernate::Boot {
                battery_mv: io.board.boot_voltage_mv(),
                cells: cfg.cli_caps.battery_cells(),
                was_hibernating,
                pin_reset: pure::reset::by_pin(reset.reason),
            },
            &mut sampler,
            &wdt_p,
            &mut store,
        )
        .await;
    }

    // (12) The radio service on the radio executor.
    let radio_spawner = chip::irq::start_radio_executor();
    match radio_task(service) {
        Ok(token) => radio_spawner.spawn(token),
        Err(e) => error!("cannot spawn the radio task: {e:?}"),
    }

    // The environment sensors (feature `env-sensors`, a board with the bus). Spawned for every
    // role, the KISS modem included: the task only fills the cache `query_sensors` reads, at a
    // few bus operations a minute.
    #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
    if let Some(hw) = env_i2c {
        spawn!(spawner, "env sensors", chip::env_i2c::env_task(hw));
    }

    // The GPS (feature `gps`, a board with a receiver): its settings come from the prefs the role
    // just loaded, then its task runs. A server wants the fixed 5-minute time-sync window.
    #[cfg(feature = "gps")]
    if let Some(hw) = gps {
        if Ro::KIND == RoleKind::KissModem {
            // The modem has no GPS: the rail and reset pins keep their off levels.
            core::mem::forget(hw);
        } else {
            // The duty cycle, the first-fix window and the GPS guard (a server fences around its
            // configured position).
            embermesh::gps::apply_boot_prefs(
                &em_app::gps::GpsHandle,
                driver.role().prefs(),
                Ro::KIND != RoleKind::Companion,
            );
            spawn!(spawner, "gps", chip::gps::gps_task(hw));
        }
    }

    // The RS-232 bridge's UART (feature `rs232-bridge`, repeater only): the task opens it when
    // the role's boot (or a later `bridge.*` command) asks for the bridge.
    #[cfg(feature = "rs232-bridge")]
    match bridge_uart {
        Some(hw) if Ro::KIND == RoleKind::Repeater => {
            spawn!(
                spawner,
                "bridge uart",
                chip::bridge_uart::bridge_uart_task(hw)
            );
        }
        Some(_) => {}
        None => warn!("bridge: this board has no bridge UART"),
    }

    // (13) BLE, companion only. Failure leaves the companion on USB.
    let ble = if Ro::KIND == RoleKind::Companion {
        start_ble(
            spawner,
            sdc_parts,
            mpsl,
            driver.role().prefs(),
            B::SPEC.manufacturer,
        )
    } else {
        None
    };

    // (14) The board task and the LED task. `leds_disabled` keeps the LEDs dark from boot.
    board::LEDS_OFF.store(
        driver.role().prefs().leds_disabled != 0,
        core::sync::atomic::Ordering::Relaxed,
    );
    let dog = wdt::start(wdt_p);
    spawn!(spawner, "board", board_task(sampler, dog, stats_ctl));
    // The KISS modem keeps every LED dark (they were parked off by `BoardDef::take`).
    if Ro::KIND != RoleKind::KissModem {
        spawn!(spawner, "led", board::led_task(leds));
    }

    // The TFT splash (`display` feature; the T1).
    #[cfg(feature = "display")]
    if let (Some(mut hw), Some(ds)) = (display, spec.display) {
        // The buttons are sampled on the interrupt-driven radio executor, so a long job on this
        // executor cannot delay a press.
        if let Some(b) = hw.buttons.take() {
            match display::button_task(b.next, b.prev, ds.prev_wakes_only) {
                Ok(token) => radio_spawner.spawn(token),
                Err(e) => error!("cannot spawn the button task: {e:?}"),
            }
        }
        // The GPS page and the 4-tap/long-press switch talk to the GPS task (`em_app::gps`).
        display::connect_gps();
        let prefs = driver.role().prefs();
        let name: heapless::String<32> = heapless::String::try_from(
            core::str::from_utf8(embermesh::prefs::cstr_bytes(&prefs.node_name)).unwrap_or("?"),
        )
        .unwrap_or_default();
        let info = pure::ui::Info {
            name,
            role: role_label(kind),
            board: spec.manufacturer,
            version: embermesh::version::VERSION_SHORT,
        };
        // ZephCore: `buzzer_quiet` 0 is audible.
        let buzzer_on = prefs.buzzer_quiet == 0;
        let leds_off = prefs.leds_disabled != 0;
        let msg_light = prefs.msg_light != 0;
        let companion = kind == RoleKind::Companion;
        let buzzer = ds.buzzer;
        spawn!(
            spawner,
            "display",
            display::display_task(hw, ds, info, companion, buzzer_on, leds_off, msg_light)
        );
        if let Some(pin) = buzzer {
            spawn!(spawner, "buzzer", display::buzzer_task(pin));
        }
        #[cfg(feature = "button-debug")]
        spawn!(spawner, "stall", display::stall_task());
    }

    // (15) The mesh loop.
    let mut hooks = Hooks {
        spec,
        radio: hooks_ctl,
        ble,
        #[cfg(feature = "display")]
        ui: HooksUi {
            next: Instant::now(),
            ready: false,
            view: display::PrefsView::default(),
            last_total: 0,
        },
    };
    run_mesh(driver, &mut store, &mut io, &mut hooks).await
}

/// Builds the controller and starts BLE; the shared BLE state on success.
fn start_ble(
    spawner: Spawner,
    sdc: chip::SdcParts,
    mpsl: &'static nrf_sdc::mpsl::MultiprotocolServiceLayer<'static>,
    prefs: &NodePrefs,
    model: &'static str,
) -> Option<&'static BleShared> {
    static SDC_RNG: StaticCell<SdcRng> = StaticCell::new();
    let rng = SDC_RNG.init(SdcRng(&RNG));
    let controller = match mpsl::build_sdc(sdc, rng, mpsl) {
        Ok(c) => c,
        Err(e) => {
            error!("SoftDevice Controller init failed: {e:?}; BLE is off");
            return None;
        }
    };
    let params: BleParams = ble_params(prefs);
    // `ble_off` (the Bluetooth page's switch) keeps BLE silent from boot.
    BLE.set_enabled(prefs.ble_disabled == 0);
    match chip::ble::start(spawner, controller, &BLE, params, model) {
        Ok(()) => Some(&BLE),
        Err(e) => {
            error!("BLE start failed: {e:?}; BLE is off");
            None
        }
    }
}

/// Declares the firmware entry point of a binary: `firmware!(BoardType, Companion)`, `Repeater`,
/// `RoomServer`, `Sensor` or `Kiss`. With feature `rs232-bridge` the repeater carries the RS-232
/// bridge.
///
/// `firmware!(BoardType, Repeater, MyExt, MyExt::blank())` links an extension into the repeater: a
/// type that implements `embermesh::extension::RepeaterExt`, and a constant expression for its
/// blank. All bytes of the blank must be zero. The extension lives inside the role's static. `docs/extensions.md`
/// says what the workspace of such a binary needs.
///
/// Emits the zero-initialised role static in `.bss.em_role` (the linker
/// rejects a non-zero initializer in a `.bss` section, so a role whose blank is not all zero
/// fails the build), the executor and the main task.
#[macro_export]
macro_rules! firmware {
    ($board:ty, Companion) => {
        $crate::__firmware!(
            $board,
            $crate::CompanionRoleT,
            <$crate::CompanionRoleT>::blank($crate::PortRadio),
            $crate::RoleKind::Companion,
            $crate::MultiLink::new($crate::UsbLink(&$crate::USB), $crate::BleLink(&$crate::BLE))
        );
    };
    ($board:ty, Repeater) => {
        $crate::__firmware!(
            $board,
            $crate::RepeaterRoleT,
            $crate::blank_repeater(),
            $crate::RoleKind::Repeater,
            $crate::NullLink
        );
    };
    ($board:ty, Repeater, $ext:ty, $blank:expr) => {
        $crate::__firmware!(
            $board,
            $crate::RepeaterExtRoleT<$ext>,
            $crate::blank_repeater_ext::<$ext>($blank),
            $crate::RoleKind::Repeater,
            $crate::NullLink
        );
    };
    ($board:ty, RoomServer) => {
        $crate::__firmware!(
            $board,
            $crate::RoomServerRoleT,
            <$crate::RoomServerRoleT>::blank($crate::PortRadio),
            $crate::RoleKind::RoomServer,
            $crate::NullLink
        );
    };
    ($board:ty, Sensor) => {
        $crate::__firmware!(
            $board,
            $crate::SensorRoleT,
            <$crate::SensorRoleT>::blank($crate::PortRadio),
            $crate::RoleKind::Sensor,
            $crate::NullLink
        );
    };
    ($board:ty, Kiss) => {
        $crate::__firmware!(
            $board,
            $crate::KissRoleT,
            <$crate::KissRoleT>::blank($crate::PortRadio),
            $crate::RoleKind::KissModem,
            $crate::NullLink
        );
    };
}

/// The shared body of [`firmware!`]. `$blank` is the role's blank value (`const`).
#[doc(hidden)]
#[macro_export]
macro_rules! __firmware {
    ($board:ty, $role:ty, $blank:expr, $kind:expr, $link:expr) => {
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

        #[::cortex_m_rt::entry]
        fn main() -> ! {
            static EXECUTOR: $crate::reexport::StaticCell<::embassy_executor::Executor> =
                $crate::reexport::StaticCell::new();
            let early = $crate::early_init::<$board>($kind, <$role as $crate::Role>::HAS_EXT);
            EXECUTOR
                .init(::embassy_executor::Executor::new())
                .run(|spawner| match main_task(spawner, early, ROLE.take()) {
                    Ok(token) => spawner.spawn(token),
                    Err(_) => $crate::chip::boot::reboot(),
                })
        }
    };
}

/// Starts the global logger on [`LOG`]. With `rtt` (dev images) every line also goes to RTT.
/// (Kept at the end of the file so the line numbers the log macros embed stay as they were.)
fn start_logger(level: log::LevelFilter) {
    #[cfg(feature = "rtt")]
    {
        chip::rtt::init();
        em_app::log::init_logger_tee(&LOG, level, Some(chip::rtt::tee));
    }
    #[cfg(not(feature = "rtt"))]
    em_app::log::init_logger(&LOG, level);
}

// No image here is for a bench that never transmits.
const _: () = assert!(
    !em_radio::TX_LOCKED,
    "em-radio's `tx-lock` is not for these boards"
);

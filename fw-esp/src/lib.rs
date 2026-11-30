//! EmberMesh firmware for the ESP32-S3 boards (XIAO ESP32-S3 with the Wio-SX1262, RAK3112).
//!
//! The chip layer lives in [`chip`], the board descriptions in [`board`] and [`boards`]; one
//! binary per board and role calls [`firmware!`]. Shared code branches on [`board::BoardSpec`]
//! capabilities and on [`RoleKind`].
//!
//! # Boot order
//!
//! The entry point of [`firmware!`] sets up the heap, then [`early_init`]: (1) the HAL, the reset
//! reason and the unclean-boot marker, the board (rails and LEDs parked), the logger; then the
//! esp-rtos scheduler and the thread executor, which runs [`run`]: (2) the fault console after
//! repeated unclean boots, (3) the USB-Serial-JTAG link and the watchdog (fed by the boot steps
//! from here on), (4) the entropy source and its confirmation, (5) the flash windows and the
//! stores, (6) the radio, (7) the retained wall clock, (8) the role boot, (9) the radio service on
//! its interrupt executor, (10) BLE (companion) or the network (observer, feature `wifi`), (11)
//! the board task (takes the watchdog over, gated on the mesh loop; healthy-run mark) and the LED
//! task, (12) the mesh loop.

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
pub mod chip;
#[cfg(feature = "wifi")]
pub mod net;
pub mod pure;

use em_app::ble::{BleParams, BleShared, ble_params};
use em_app::clock::MIN_VALID_TIME;
use em_app::fault::{BANNER, FaultCmd, FaultConsole};
use em_app::link::UsbMode;
use em_app::log::{LogRing, default_level, level_policy};
use em_app::storage::device::FlashFault;
use em_app::storage::device::NoExt;
use em_app::{
    EmbassyMillis, MeshHooks, MeshIo, RadioCtlAdapter, RetainedSink, RngCell, boot_role,
    install_port, run_mesh,
};
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_time::{Duration, Instant, Timer};
use embermesh::cli::{CliCaps, DfuSupport, PowerSaving, Role as CliRole};
use embermesh::clock::WallClock;
use embermesh::effects::RebootKind;
use embermesh::link::CompanionLink;
use embermesh::prefs::{BuildDefaults, NodePrefs};
use embermesh::role::{BootCfg, BootInPlace, Halt, Persist, Role, RoleInfo};
use esp_hal::gpio::Level;
use esp_hal::peripherals::{BT, FLASH};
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
use pure::reset::{REASON_LEN, reset_reason_text_por};

pub use em_app::PortRadio;
pub use em_app::ble::BleLink;
pub use em_app::link::{MultiLink, USB, UsbConsole, UsbLink};
pub use em_app::uplink::StaticUplink;
pub use embermesh::link::NullLink;
pub use embermesh::role::{Driver, RoleKind};
pub use embermesh::roles::companion::CompanionRole;
pub use embermesh::roles::kiss::KissRole;
pub use embermesh::roles::observer::ObserverRole;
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
/// The repeater role.
pub type RepeaterRoleT = RepeaterRole<PortRadio>;
/// The room server role.
pub type RoomServerRoleT = RoomServerRole<PortRadio>;
/// The sensor role.
pub type SensorRoleT = SensorRole<PortRadio>;
/// The KISS modem role.
pub type KissRoleT = KissRole<PortRadio>;
/// The observer role: receive only, every reception published over the WiFi/MQTT uplink.
pub type ObserverRoleT = ObserverRole<PortRadio, StaticUplink>;
/// The store: `/lfs` only (no external flash on these boards).
pub type Store = em_app::LfsStore<chip::flash::LfsRegion, em_app::storage::device::NoExt>;

/// The log sink (a RAM ring, drained to USB where the role routes logs there).
pub static LOG: LogRing = LogRing::new();
/// BLE state shared with the mesh task (companion).
pub static BLE: BleShared = BleShared::new();
/// The hardware entropy source in its cell.
static RNG: RngCell<EspEntropy> = RngCell::new();

/// Re-exports the generated `main` of [`firmware!`] needs.
#[doc(hidden)]
pub mod reexport {
    pub use esp_alloc;
    pub use esp_bootloader_esp_idf;
    pub use esp_hal;
    pub use esp_rtos;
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

/// Step 1 of the boot: the HAL, the reset reason, the board (rails and LEDs parked), the logger.
/// Call from `main` after the heap is set up and before the scheduler starts.
pub fn early_init<B: BoardDef>(kind: RoleKind) -> Early {
    let p =
        esp_hal::init(esp_hal::Config::default().with_cpu_clock(esp_hal::clock::CpuClock::max()));
    let reset = boot::take_reset_info();
    let (board, chip) = B::take(p);
    let level = if cfg!(feature = "verbose-logs") {
        level_policy(kind, false)
    } else {
        default_level(kind)
    };
    em_app::log::init_logger(&LOG, level);
    info!(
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
            boot::FAULT_CONSOLE_AFTER_PANICS
        );
    }
    Early {
        board,
        chip,
        reset,
        kind,
    }
}

/// Starts the esp-rtos scheduler (and with it the embassy time driver) on TIMG0's timer 0 and
/// software interrupt 0, which it takes out of `chip`. Call once, after [`early_init`].
pub fn start_scheduler(chip: &mut ChipParts) {
    match (chip.timg0.take(), chip.sw_int0.take()) {
        (Some(timg0), Some(sw0)) => {
            let timg0 = esp_hal::timer::timg::TimerGroup::new(timg0);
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

/// The mode the wired link runs in: [`usb_mode`], except that a `dev-stats` companion runs its
/// USB as a console so its log (the heap lines) can be read; it is then reachable over BLE only.
fn link_mode(kind: RoleKind) -> UsbMode {
    if cfg!(feature = "dev-stats") && kind == RoleKind::Companion {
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
/// byte: the user is told. The flash is installed here (it checks the partition table on the chip):
/// `erase` erases nothing unless the bond and `/lfs` windows are where this build expects them.
async fn fault_console(
    mut dog: Option<Dog>,
    flash: FLASH<'static>,
    spec: &'static BoardSpec,
    companion_usb: bool,
) -> ! {
    let layout_ok = match chip::flash::install(flash, spec) {
        Ok(()) => true,
        Err(e) => {
            error!("flash layout: {e:?}; the fault console will not erase");
            false
        }
    };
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
const HEALTHY_AFTER: Duration = Duration::from_secs(60);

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
}

impl MeshHooks for Hooks {
    fn after_step(&mut self, prefs: &NodePrefs, now_secs: u32) {
        wdt::beat();
        // Only a plausible time: an unset clock must not overwrite a valid retained one.
        if now_secs > MIN_VALID_TIME {
            retained::store(now_secs);
        }
        if let Some(ble) = self.ble {
            ble.set_name(ble_params(prefs).name);
        }
    }

    fn on_storage_usage(&mut self, usage: embermesh::storage::StorageUsage) {
        board::cache_storage_usage(usage);
    }

    fn on_factory_reset(&mut self) {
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
            Halt::Reboot(RebootKind::Normal) | Halt::Reboot(RebootKind::BleOta) => boot::reboot(),
            Halt::Reboot(RebootKind::Bootloader) => boot::reboot_to_bootloader(),
            Halt::PowerOff | Halt::LowBattery => self.power_off(),
        }
    }
}

impl Hooks {
    /// Deep sleep in ZephCore's order: the radio is already asleep (`halt` asked first), then its
    /// NRESET held low, the board's rails off, then deep sleep with the wake button armed
    /// ([`boot::deep_sleep`] waits for the confirming press to be released first).
    ///
    /// The digital pads lose their drivers in deep sleep, so every level that must stay is held
    /// at the pad: NRESET (a floating NRESET could wake the radio into standby), the rails parked
    /// for the whole run, and the board's `off_pins`.
    fn power_off(&mut self) -> ! {
        // One critical section from the first hold to the sleep: the radio executor (interrupt
        // driven) cannot run in between and drive NRESET again.
        CriticalSectionMutex::new(()).lock(|_| {
            chip::hold_pin(self.spec.lora_nreset, Level::Low);
            for out in self.parked.iter_mut() {
                out.set_pad_hold(true);
            }
            for &(gpio, level) in self.spec.off_pins {
                chip::hold_pin(gpio, level);
            }
            boot::deep_sleep(self.spec.wake_button)
        })
    }
}

// --- the run ----------------------------------------------------------------------------------

/// The build-time values of `spec`'s board.
fn build_defaults(spec: &BoardSpec) -> BuildDefaults {
    BuildDefaults {
        max_tx_power_dbm: Some(spec.lora.max_power_dbm),
        ..BuildDefaults::default()
    }
}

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
        power_saving: PowerSaving::Stored,
        pwrmgt: false,
        auto_shutdown: false,
        radio_led: spec.radio_led,
        hb_led: spec.hb_led,
        battery_full_mv: spec.battery_full_mv,
        build: build_defaults(spec),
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
        wake: _wake,
        parked,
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
        timg0: _,
        timg1,
        sw_int0: _,
        sw_int1,
        lpwr: _lpwr,
    } = chip;

    // (2) Repeated unclean boots: the fault console instead of the mesh.
    if em_app::fault::should_enter_fault_console(reset.consecutive_panics()) {
        wired::start(spawner, usb, UsbMode::Console);
        fault_console(wdt::start(timg1), flash, spec, false).await;
    }

    // (3) The wired link in the role's mode. The watchdog runs from here on: the boot steps feed
    // it until the board task takes it over, gated on the mesh loop.
    wired::start(spawner, usb, link_mode(kind));
    let mut dog = wdt::start(timg1);
    // `fault-test` (bench only): panic until the fault console runs, to test it on hardware.
    #[cfg(feature = "fault-test")]
    if reset.consecutive_panics() < boot::FAULT_CONSOLE_AFTER_PANICS {
        Timer::after_millis(500).await;
        panic!("fault test");
    }
    info!("reset: {}", reset_text(&reset).as_str());
    info!(
        "heap: {} bytes free, {} used",
        esp_alloc::HEAP.free(),
        esp_alloc::HEAP.used()
    );

    // (4) Entropy: keys only after the source is confirmed. A missing or stuck source records
    // its own cause before the abort.
    em_app::set_fault_hook(|| boot::record_and_reset(PanicSource::Rng));
    RNG.install(EspEntropy::new(rng, adc1));
    let mut id_rng = match RNG.confirm() {
        Ok(r) => r,
        Err(e) => {
            error!("entropy source rejected: {e:?}");
            fault_console(dog, flash, spec, link_mode(kind) == UsbMode::Companion).await;
        }
    };
    feed(&mut dog);
    let mut jitter = RNG.rng();
    // The KISS modem hands its RNG output to the host (GET_RANDOM): health-tested fills only.
    let mut tested = RNG.tested_rng();

    // (5) The flash windows and the store. A layout mismatch leaves every region read-only:
    // the store opens degraded and nothing is written.
    if let Err(e) = chip::flash::install(flash, spec) {
        error!("flash layout: {e:?}; storage is read-only");
    }
    let (mut store, report) = Store::open(LfsRegion::new(), None::<NoExt>);
    info!("storage: {report}");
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

    // (6) The radio: pins to chip, service and port; the role talks to the port.
    let (service, port) = radio::build(lora, spec.lora);
    let ctl = port.control();
    let hooks_ctl = port.control();
    install_port(port);
    let mut radio_ctl = RadioCtlAdapter::new(ctl, spec.lora);

    let mut esp_board = EspBoard::new(spec, reset_text(&reset));
    let shutdown = match embermesh::datastore::take_shutdown_reason(&mut store).await {
        Ok(code) => embermesh::datastore::shutdown_reason_str(code),
        Err(e) => {
            warn!("shutdown reason unreadable: {e}");
            embermesh::datastore::shutdown_reason_str(embermesh::datastore::SHUTDOWN_NONE)
        }
    };
    info!("last shutdown: {shutdown}");
    esp_board.set_shutdown_reason(shutdown);

    // (7) The wall clock, restored from the retained block if it is intact.
    let ms = EmbassyMillis;
    let mut wall = WallClock::with_sink(
        EmbassyMillis,
        RetainedSink {
            store: retained::store,
        },
        0,
    );
    let mut clock_restored = false;
    if let Some(t) = em_app::clock::restore(&mut wall, retained::load_words()) {
        info!("clock restored from retained RAM: {t}");
        clock_restored = true;
    }

    // (8) The role boots in place.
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
        board: &mut esp_board,
        radio: &mut radio_ctl,
    };
    feed(&mut dog);
    if let Err(e) = boot_role(driver, &mut store, &cfg, &mut io, &mut id_rng).await {
        // A reset with a panic marker: after a second failure in a row the fault console runs.
        panic!("role boot failed: {e}");
    }
    feed(&mut dog);
    if clock_restored {
        use meshcore::time::{MillisClock, RtcClock};
        driver.role_mut().trust_clock(io.wall.now(), ms.millis());
    }

    // (9) The radio service on the radio executor.
    let radio_spawner = radio::start_radio_executor(sw_int1);
    spawn!(radio_spawner, "the radio task", radio_task(service));

    // (10) BLE, companion only. Failure leaves the companion on USB.
    #[cfg(feature = "dev-stats")]
    chip::entropy_probe::log("before BLE");
    let ble = if Ro::KIND == RoleKind::Companion {
        start_ble(spawner, bt, driver.role().prefs())
    } else {
        None
    };
    #[cfg(feature = "dev-stats")]
    chip::entropy_probe::log("after the BLE controller start");
    // (10) The network, observer only. Failure leaves the observer receiving without an uplink.
    #[cfg(feature = "wifi")]
    if Ro::KIND == RoleKind::Observer {
        start_net(spawner, net::NetParts { wifi, sha, rsa });
        feed(&mut dog);
    }
    #[cfg(not(feature = "wifi"))]
    let _ = (wifi, sha, rsa);

    // (11) The board task and the LED task. `leds_disabled` keeps the LEDs dark from boot.
    board::LEDS_OFF.store(
        driver.role().prefs().leds_disabled != 0,
        core::sync::atomic::Ordering::Relaxed,
    );
    feed(&mut dog);
    spawn!(spawner, "board", board_task(dog));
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
    };
    run_mesh(driver, &mut store, &mut io, &mut hooks).await
}

/// Starts BLE; the shared BLE state on success.
fn start_ble(spawner: Spawner, bt: BT<'static>, prefs: &NodePrefs) -> Option<&'static BleShared> {
    let params: BleParams = ble_params(prefs);
    // `ble_off` keeps BLE silent from boot.
    BLE.set_enabled(prefs.ble_disabled == 0);
    match chip::ble::start(spawner, bt, &BLE, params) {
        Ok(()) => Some(&BLE),
        Err(e) => {
            error!("BLE start failed: {e:?}; BLE is off");
            None
        }
    }
}

/// Starts the observer's network side: the WiFi station, TCP/IP, TLS and the MQTT session. TLS
/// takes a key-grade handle of the TRNG (its startup test runs again here); SNTP's nonces take
/// the tested one.
#[cfg(feature = "wifi")]
fn start_net(spawner: Spawner, parts: net::NetParts) {
    let tls_rng = match RNG.confirm() {
        Ok(r) => r,
        Err(e) => {
            error!("net: entropy source rejected: {e:?}; no uplink");
            return;
        }
    };
    match net::start(spawner, parts, tls_rng, RNG.tested_rng()) {
        Ok(()) => info!("net: started, heap {} bytes free", esp_alloc::HEAP.free()),
        Err(e) => error!("net: {e}; no uplink"),
    }
}

/// Declares the firmware entry point of a binary: `firmware!(BoardType, Companion)`, `Repeater`,
/// `RoomServer`, `Sensor`, `Kiss` or `Observer` (needs feature `wifi`).
///
/// Emits the ESP-IDF app descriptor (the bootloader checks it), the heap, the zero-initialised
/// role static, the executor and the main task.
#[macro_export]
macro_rules! firmware {
    ($board:ty, Companion) => {
        $crate::__firmware!(
            $board,
            $crate::CompanionRoleT,
            <$crate::CompanionRoleT>::blank($crate::PortRadio),
            $crate::RoleKind::Companion,
            $crate::MultiLink::new($crate::UsbLink(&$crate::USB), $crate::BleLink(&$crate::BLE)),
            // BLE controller allocations come from the heap: 72 KiB on top of the reclaimed
            // RAM (35.8 KB in use with BLE up on hardware).
            {
                $crate::reexport::esp_alloc::heap_allocator!(size: 72 * 1024);
            }
        );
    };
    ($board:ty, Repeater) => {
        $crate::__firmware!(
            $board,
            $crate::RepeaterRoleT,
            <$crate::RepeaterRoleT>::blank($crate::PortRadio),
            $crate::RoleKind::Repeater,
            $crate::NullLink,
            {}
        );
    };
    ($board:ty, RoomServer) => {
        $crate::__firmware!(
            $board,
            $crate::RoomServerRoleT,
            <$crate::RoomServerRoleT>::blank($crate::PortRadio),
            $crate::RoleKind::RoomServer,
            $crate::NullLink,
            {}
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
            // RAM (the WiFi driver takes 50 to 80 KiB, a TLS handshake 40 to 50 KiB more).
            {
                $crate::reexport::esp_alloc::heap_allocator!(size: 112 * 1024);
            }
        );
    };
}

/// The shared body of [`firmware!`]. `$blank` is the role's zero-initialised value; `$extra_heap`
/// adds the role's heap on top of the 64 KiB of reclaimed bootloader RAM (`{}` for none).
#[doc(hidden)]
#[macro_export]
macro_rules! __firmware {
    ($board:ty, $role:ty, $blank:expr, $kind:expr, $link:expr, $extra_heap:block) => {
        $crate::reexport::esp_bootloader_esp_idf::esp_app_desc!();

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
            // The 64 KiB the second-stage bootloader used, reclaimed for the heap, then the
            // role's extra heap.
            $crate::reexport::esp_alloc::heap_allocator!(
                #[$crate::reexport::esp_hal::ram(reclaimed)] size: 64 * 1024
            );
            $extra_heap;
            let mut early = $crate::early_init::<$board>($kind);
            $crate::start_scheduler(&mut early.chip);
            EXECUTOR
                .init($crate::reexport::esp_rtos::embassy::Executor::new())
                .run(|spawner| match main_task(spawner, early, ROLE.take()) {
                    Ok(token) => spawner.spawn(token),
                    Err(_) => $crate::chip::boot::reboot(),
                })
        }
    };
}

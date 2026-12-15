//! The T-Deck's GPS receiver (feature `tdeck-ui`): a hand-fitted NMEA module on UART1, GPIO43
//! (the chip's TX, the module's RX) and GPIO44 (the chip's RX, the module's TX), as upstream
//! MeshCore's T-Deck variant wires it.
//!
//! The duty cycle, the fix validation and everything the roles and the UI see are em-app's
//! (`em_app::gps`, the same code the nRF boards run); this module is only its [`GpsPort`]:
//!
//! - **No enable pin.** The T-Deck has no GPS supply switch or reset line, so the module runs
//!   whenever the board is on (it loses power with the peripheral rail at a power-off when it
//!   hangs off that rail). "Off" and the standby of the duty cycle only close the UART; the module
//!   keeps its almanac and time, so a wake is a hot start ([`CAPS`]).
//! - **Speed.** The first time the receiver is switched on, the UART listens at each speed of
//!   [`BAUDS`] in turn (38400 first, upstream MeshCore's speed, then 115200 and 9600) until a
//!   line with a good checksum comes in, and keeps that speed for the rest of the run. No answer
//!   at any speed leaves it at 38400: em-app's probe then finds no sentences and reports the GPS
//!   as not found. Only the first [`PROBE_SWITCH_ONS`] switch-ons of a boot probe ([`Detection`]),
//!   so a board without a module does not spend 4.5 s at every wake of the duty cycle; the
//!   warning is logged once, when the last probe missed.
//! - **Module type.** Once the speed is known, it sends the version queries of
//!   [`QUERIES`](crate::pure::gps_probe::QUERIES) and the u-blox `MON-VER` poll once and logs the
//!   module family and the identification replies (none of the queries changes a setting):
//!   `TXT` sentences and the version replies in full, any other proprietary sentence by its id
//!   only, since some (`$PUBX,00`, `$PQTMPVT`, `$PSTI`) carry a position.
//! - **Bench log.** The `verbose-logs` builds log a summary every [`TALLY_MS`]: satellites in view
//!   per constellation, the `GGA` fix quality and satellites used, the `RMC` status. Never a
//!   position.
//!
//! The task runs on the radio's interrupt executor ([`gps_task`]), as the RS-232 bridge's UART
//! does: the main executor can stall for tens of milliseconds (flash writes, the mesh step, a
//! display frame), longer than the UART's 128-byte receive FIFO lasts at 38400 baud.

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};

use em_app::gps::{GpsCaps, GpsPort, GpsRx};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, with_timeout};
use embermesh::gps::nmea::Nmea;
use esp_hal::Async;
use esp_hal::gpio::{AnyPin, Input, InputConfig, Pull};
use esp_hal::peripherals::UART1;
use esp_hal::uart::{Config, RxConfig, RxError, Uart};
use log::{info, warn};

use crate::pure::gps_probe::{
    BAUDS, Detection, Lines, PROBE_SWITCH_ONS, QUERIES, UBX_MON_VER, UbxVersion, banner,
    checked_body, identify, nmea_command,
};

/// The receive FIFO level (of 128 bytes) that wakes the task, as the bridge's UART.
const RX_WAKE_LEVEL: u16 = 32;
/// FIFO overflows read past at once in a row before a read counts as an error (the caller's
/// pause).
const OVERFLOW_REREADS: usize = 8;
/// How long each speed is listened to. A module sends at least once a second.
const DETECT_MS: u64 = 1_500;
/// How long the replies to the version queries are collected.
const IDENTIFY_MS: u64 = 1_500;
/// Banner lines logged at most during the identification.
const BANNERS_MAX: u32 = 8;
/// How often the bench builds log the sky summary.
pub const TALLY_MS: u64 = 10_000;

/// The module stays powered between windows (there is no switch), so a wake is a hot start.
pub const CAPS: GpsCaps = GpsCaps {
    standby_keeps_state: true,
};

/// What the board gives the GPS task.
pub struct GpsHw {
    /// UART1.
    pub uart: UART1<'static>,
    /// The chip's TX line (the module's RX), GPIO43.
    pub tx: AnyPin<'static>,
    /// The chip's RX line (the module's TX), GPIO44.
    pub rx: AnyPin<'static>,
}

impl core::fmt::Debug for GpsHw {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GpsHw").finish_non_exhaustive()
    }
}

/// The hardware from the board module, until the boot takes it.
static HW: Mutex<CriticalSectionRawMutex, RefCell<Option<GpsHw>>> = Mutex::new(RefCell::new(None));
/// The board wired a receiver (the UI shows its rows).
static WIRED: AtomicBool = AtomicBool::new(false);

/// Hands the receiver's UART over (the board module's `take`).
pub fn provide(hw: GpsHw) {
    HW.lock(|c| *c.borrow_mut() = Some(hw));
    WIRED.store(true, Ordering::Relaxed);
}

/// Takes the hardware [`provide`] handed over (the boot, once).
pub fn take() -> Option<GpsHw> {
    HW.lock(|c| c.borrow_mut().take())
}

/// The board wired a receiver and its task runs (or will).
pub fn wired() -> bool {
    WIRED.load(Ordering::Relaxed)
}

/// The receiver as the UI shows it: `None` on a board without one.
pub fn ui_status() -> Option<em_ui::model::GpsStatus> {
    use embermesh::gps::GpsLink as _;
    wired().then(|| {
        em_app::ui_bridge::gps_status(em_app::gps::GpsHandle.available(), &em_app::gps::state())
    })
}

/// Opens UART1 at `baud`; with `tx`, GPIO43 drives the module's RX (idle high).
fn open(hw: &mut GpsHw, baud: u32, tx: bool) -> Option<Uart<'_, Async>> {
    let cfg = Config::default()
        .with_baudrate(baud)
        .with_rx(RxConfig::default().with_fifo_full_threshold(RX_WAKE_LEVEL));
    let uart = match Uart::new(hw.uart.reborrow(), cfg) {
        Ok(u) => u,
        Err(e) => {
            warn!("gps: UART1 at {baud} baud refused: {e:?}");
            return None;
        }
    };
    // Idle high with nothing attached, so a loose line does not read as noise.
    let rx = Input::new(hw.rx.reborrow(), InputConfig::default().with_pull(Pull::Up));
    let uart = uart.with_rx(rx);
    let uart = if tx {
        uart.with_tx(hw.tx.reborrow())
    } else {
        uart
    };
    Some(uart.into_async())
}

/// Listens at each speed of [`BAUDS`] for [`DETECT_MS`]; the first that brings a line with a
/// good checksum.
async fn detect(hw: &mut GpsHw) -> Option<u32> {
    for baud in BAUDS {
        let Some(mut uart) = open(hw, baud, false) else {
            continue;
        };
        let (mut lines, mut nmea) = (Lines::new(), Nmea::new());
        let (mut good, mut bad) = (0u32, 0u32);
        let mut buf = [0u8; 64];
        let end = Instant::now() + Duration::from_millis(DETECT_MS);
        while good < 2 {
            let left = end.saturating_duration_since(Instant::now());
            if left == Duration::from_ticks(0) {
                break;
            }
            let Ok(r) = with_timeout(left, uart.read_async(&mut buf)).await else {
                break;
            };
            let n = r.unwrap_or(0);
            for &b in &buf[..n] {
                // GGA and RMC through the node's own parser, the other types by their checksum.
                let _ = nmea.feed(b);
                if let Some(line) = lines.feed(b) {
                    if checked_body(line).is_some() {
                        good += 1;
                    } else {
                        bad += 1;
                    }
                }
            }
        }
        if good > 0 {
            info!(
                "gps: NMEA at {baud} baud ({good} good lines, {bad} bad, {} GGA/RMC)",
                nmea.accepted()
            );
            return Some(baud);
        }
        info!("gps: nothing at {baud} baud ({bad} bad lines)");
    }
    None
}

/// Sends the version queries at `baud` and logs what the module says about itself.
async fn identify_module(hw: &mut GpsHw, baud: u32) {
    let Some(mut uart) = open(hw, baud, true) else {
        return;
    };
    let mut cmd: heapless::Vec<u8, 24> = heapless::Vec::new();
    for q in QUERIES {
        if nmea_command(q, &mut cmd) {
            let _ = uart.write_async(&cmd).await;
        }
    }
    let _ = uart.write_async(&UBX_MON_VER).await;
    let _ = uart.flush_async().await;
    let (mut lines, mut ubx) = (Lines::new(), UbxVersion::default());
    let (mut named, mut banners) = (None, 0u32);
    let mut buf = [0u8; 64];
    let end = Instant::now() + Duration::from_millis(IDENTIFY_MS);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left == Duration::from_ticks(0) {
            break;
        }
        let Ok(r) = with_timeout(left, uart.read_async(&mut buf)).await else {
            break;
        };
        for &b in &buf[..r.unwrap_or(0)] {
            ubx.feed(b);
            let Some(body) = lines.feed(b).and_then(checked_body) else {
                continue;
            };
            if named.is_none() {
                named = identify(body);
            }
            // Identification sentences in full, other proprietary ones by their id only: a
            // `$PUBX,00` or `$PQTMPVT` carries a position.
            if let Some(b) = banner(body)
                && banners < BANNERS_MAX
            {
                banners += 1;
                info!("gps: says {b}");
            }
        }
    }
    if let Some(v) = ubx.version() {
        info!(
            "gps: u-blox MON-VER: {}",
            core::str::from_utf8(v).unwrap_or("?")
        );
        named = named.or(Some("u-blox"));
    }
    match named {
        Some(m) => info!("gps: module: {m}"),
        None => info!("gps: module did not name itself (no reply to PMTK, PCAS, PQTM or UBX)"),
    }
}

/// [`GpsHw`] as a [`GpsPort`].
struct Port {
    hw: GpsHw,
    /// The speed found by [`detect`], or the probes missed this boot.
    detection: Detection,
}

/// The open UART.
struct Rx<'a> {
    uart: Uart<'a, Async>,
    #[cfg(feature = "verbose-logs")]
    log: bench::Tally,
}

impl GpsRx for Rx<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> usize {
        for _ in 0..OVERFLOW_REREADS {
            match self.uart.read_async(buf).await {
                Ok(n) => {
                    #[cfg(feature = "verbose-logs")]
                    self.log.feed(&buf[..n]);
                    return n;
                }
                // The FIFO overflowed while the chip could not drain it (a flash erase stops
                // every interrupt for longer than its 128 bytes last). The driver reset it and
                // the line is lost; read on at once: the caller's pause after an error is longer
                // than the FIFO lasts, so it would overflow again, and again, until the module's
                // burst of sentences ends.
                Err(RxError::FifoOverflowed) => {
                    log::debug!("gps: UART read: FifoOverflowed");
                }
                // A framing, parity or glitch error: the caller pauses before it reads again.
                Err(e) => {
                    log::debug!("gps: UART read: {e:?}");
                    return 0;
                }
            }
        }
        // Overflow after overflow: something keeps it set. The caller's pause, so this cannot
        // spin.
        0
    }
}

impl GpsPort for Port {
    type Rx<'a> = Rx<'a>;

    async fn power_on(&mut self) -> Rx<'_> {
        // Only the first switch-ons of a boot probe: with no module fitted, a probe costs
        // about 4.5 s at every wake of the duty cycle.
        if self.detection.should_probe() {
            let found = detect(&mut self.hw).await;
            if let Some(b) = found {
                identify_module(&mut self.hw, b).await;
            }
            if self.detection.record(found) {
                warn!(
                    "gps: no NMEA on GPIO44 at {:?} baud after {} switch-ons; not probing again \
                     until a restart, listening at {}",
                    BAUDS, PROBE_SWITCH_ONS, BAUDS[0]
                );
            }
        }
        let baud = self.detection.baud();
        match open(&mut self.hw, baud, true) {
            Some(uart) => Rx {
                uart,
                #[cfg(feature = "verbose-logs")]
                log: bench::Tally::new(),
            },
            // esp-hal refused a speed of `BAUDS` (logged by `open`): that does not get better,
            // and nothing else uses UART1. The GPS task stops here; the node runs on without it.
            None => core::future::pending().await,
        }
    }

    /// No supply switch: the UART closes with the [`Rx`]; the module keeps running.
    fn power_off(&mut self) {}
}

/// Runs em-app's GPS duty cycle over the T-Deck's UART1. Spawn it on the radio executor.
#[embassy_executor::task]
pub async fn gps_task(hw: GpsHw) -> ! {
    em_app::gps::run(
        Port {
            hw,
            detection: Detection::new(),
        },
        CAPS,
    )
    .await
}

/// The bench builds' NMEA summary.
#[cfg(feature = "verbose-logs")]
mod bench {
    use embassy_time::{Duration, Instant};
    use log::info;

    use crate::pure::gps_probe::{Lines, SkyTally, banner, checked_body};

    /// Lines, the running tally and when it was last logged.
    pub(super) struct Tally {
        lines: Lines,
        sky: SkyTally,
        bad: u32,
        at: Instant,
        /// A hash of the last banner logged: a module that repeats one every second (an
        /// L76K's `ANTENNA OPEN`) is logged again only with the tally.
        last_banner: u32,
    }

    impl Tally {
        pub(super) fn new() -> Self {
            Self {
                lines: Lines::new(),
                sky: SkyTally::default(),
                bad: 0,
                at: Instant::now(),
                last_banner: 0,
            }
        }

        /// Takes received bytes; logs the tally every [`super::TALLY_MS`], and banner lines
        /// ([`banner`]: `TXT` and identification replies in full, other proprietary sentences
        /// by their id) when they change.
        pub(super) fn feed(&mut self, bytes: &[u8]) {
            for &b in bytes {
                let Some(line) = self.lines.feed(b) else {
                    continue;
                };
                match checked_body(line) {
                    Some(body) => {
                        // Identification sentences in full, other proprietary ones by their id
                        // only (`$PUBX,00` and the like carry a position).
                        if let Some(b) = banner(body) {
                            // FNV-1a of what is shown.
                            let h = b.shown().iter().fold(0x811c_9dc5u32, |h, &c| {
                                (h ^ u32::from(c)).wrapping_mul(0x0100_0193)
                            });
                            if h != self.last_banner {
                                self.last_banner = h;
                                info!("gps: {b}");
                            }
                        }
                        self.sky.take(body);
                    }
                    None => self.bad += 1,
                }
            }
            if self.at.elapsed() >= Duration::from_millis(super::TALLY_MS) {
                info!("gps: {}, {} bad", self.sky, self.bad);
                self.at = Instant::now();
                self.last_banner = 0;
            }
        }
    }
}

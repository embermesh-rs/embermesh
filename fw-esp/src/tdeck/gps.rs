//! The T-Deck's GPS receiver (feature `tdeck-ui`): a hand-fitted NMEA module on UART1, GPIO43
//! (the chip's TX, the module's RX) and GPIO44 (the chip's RX, the module's TX), as upstream
//! MeshCore's T-Deck variant wires it.
//!
//! The duty cycle, the fix validation and everything the roles and the UI see are em-app's
//! (`em_app::gps`, the same code the nRF boards run); this module is only its [`GpsPort`]:
//!
//! - **No enable pin.** The T-Deck has no GPS supply switch or reset line, so the module is
//!   powered whenever the board is on (it loses power with the peripheral rail at a power-off
//!   when it hangs off that rail). A u-blox module (one that answered `MON-VER`) is put into
//!   software standby with `UBX-RXM-PMREQ` whenever the duty cycle switches the GPS off ("off",
//!   and between fixes); the port then listens that it falls silent, and asks again if not
//!   ([`Link::standby`]). It is woken by an edge on its RX line at the next switch-on, which then
//!   sets it to one solution a second with only `GGA` and `RMC` (RAM layer only, lost at every
//!   standby, so sent after every wake: [`crate::pure::tdeck_power`]). Other modules keep
//!   running; for them "off" only closes the UART. Either way the module keeps its time and
//!   orbits, so a wake is a hot start ([`CAPS`]).
//! - **Boot.** The task probes the module before the duty cycle starts (with a wake edge first, in
//!   case the previous run left it in standby), so a GPS that is off from boot is put into standby
//!   too. Meanwhile the receiver counts as present and a switch is kept: it applies when the probe
//!   is done (about 4 s with a module, 9 s without).
//! - **Speed.** The probe listens at each speed of [`BAUDS`] in turn (38400 first, upstream
//!   MeshCore's speed, then 115200 and 9600) until a line with a good checksum comes in, and keeps
//!   that speed for the rest of the run. It probes at most [`BOOT_PROBES`] times at boot, and
//!   again at a switch-on while the speed is unknown ([`Detection`]), so a module that answers
//!   late is still found. No answer at any speed leaves it at 38400: em-app then hears no sentence
//!   in the 10 s after the switch-on, reports the GPS as not found and does not switch it on again
//!   until a restart. The warning is logged once, when the last probe at boot missed.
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
use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embermesh::gps::nmea::Nmea;
use esp_hal::Async;
use esp_hal::gpio::{AnyPin, Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::peripherals::UART1;
use esp_hal::uart::{Config, RxConfig, RxError, Uart};
use log::{info, warn};

use crate::pure::gps_probe::{
    BAUDS, BOOT_PROBES, Detection, Lines, QUERIES, UBX_MON_VER, UbxVersion, banner, checked_body,
    identify, nmea_command,
};
#[cfg(feature = "verbose-logs")]
use crate::pure::tdeck_power::AckScan;
use crate::pure::tdeck_power::{
    GPS_WAKE, GpsPower, UBX_PMREQ_STANDBY, WakeStep, standby_settle_ms, ubx_valset_nmea,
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
/// How long a woken module has to send its first sentence (the bench builds wait for it).
#[cfg(feature = "verbose-logs")]
const WAKE_MS: u64 = 2_000;
/// How long the images for use give a woken module before they configure it.
#[cfg(not(feature = "verbose-logs"))]
const WAKE_SETTLE_MS: u64 = 1_000;
/// How long the module has to answer the configuration (each of two tries; bench builds).
#[cfg(feature = "verbose-logs")]
const ACK_MS: u64 = 1_000;
/// The longest a frame, or the version queries together, may take to go out (69 bytes take 72 ms
/// at 9600 baud).
const FLUSH_MS: u64 = 200;
/// How often a u-blox module is asked to go into standby before the port gives up on it.
const STANDBY_TRIES: u8 = 3;
/// How long nothing may come from a module in standby. An awake one sends every second.
const QUIET_MS: u64 = 1_200;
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
    wired().then(|| {
        // One read: position, its time and the switch belong together.
        let s = em_app::gps::ui_snapshot();
        em_app::ui_bridge::gps_status(s.available, &s.state, s.pos_at_ms)
    })
}

/// Opens UART1 at `baud`; with `tx`, GPIO43 drives the module's RX (idle high). Not inlined:
/// one copy serves the probe, the switch-on and the standby.
#[inline(never)]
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

/// Drives the chip's TX line (the module's RX) high after the UART let go of it, so the line
/// makes no edge that would wake a module in standby. esp-hal's GPIO drivers do not reset the
/// pin when dropped (only the UART's pin guard disconnects it), so the level stays.
fn park_tx(hw: &mut GpsHw) {
    let _ = Output::new(hw.tx.reborrow(), Level::High, OutputConfig::default());
}

/// Writes `bytes` (at most the 128 bytes of the empty transmit FIFO) and waits until they are out,
/// so that closing the UART cannot cut the frame short. The wait does not hold the executor, which
/// it shares with the radio: a 69-byte frame takes 6 ms at 115200 baud and 72 ms at 9600.
/// False when they did not all go: a transmitter that was cut off in the middle of a frame has
/// been seen to stay stuck through the next opening, and its flush then never ends.
async fn write_out(uart: &mut Uart<'_, Async>, bytes: &[u8]) -> bool {
    uart.write(bytes) == Ok(bytes.len())
        && with_timeout(Duration::from_millis(FLUSH_MS), uart.flush_async())
            .await
            .is_ok()
}

/// Opens the UART at `baud`, sends `bytes` ([`write_out`]) and parks the TX line. True when all
/// went.
async fn send(hw: &mut GpsHw, baud: u32, bytes: &[u8]) -> bool {
    let ok = match open(hw, baud, true) {
        Some(mut uart) => write_out(&mut uart, bytes).await,
        None => false,
    };
    park_tx(hw);
    ok
}

/// Listens for [`QUIET_MS`] without driving the module's RX line (an edge there would wake it):
/// true when nothing came. A line error alone is not a byte from the module.
async fn quiet(hw: &mut GpsHw, baud: u32) -> bool {
    let Some(mut uart) = open(hw, baud, false) else {
        return true;
    };
    let heard = async {
        let mut buf = [0u8; 64];
        while !matches!(uart.read_async(&mut buf).await, Ok(n) if n > 0) {
            Timer::after_millis(50).await;
        }
    };
    with_timeout(Duration::from_millis(QUIET_MS), heard)
        .await
        .is_err()
}

/// Listens at each speed of [`BAUDS`] for [`DETECT_MS`]; the first that brings a line with a
/// good checksum.
async fn detect(hw: &mut GpsHw) -> Option<u32> {
    // Wakes a module that a previous run left in standby; harmless to one that is awake.
    send(hw, BAUDS[0], &GPS_WAKE).await;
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

/// Sends the version queries at `baud` and logs what the module says about itself. True when it
/// answered `MON-VER` (a u-blox, whose power the port manages).
async fn identify_module(hw: &mut GpsHw, baud: u32) -> bool {
    let Some(mut uart) = open(hw, baud, true) else {
        return false;
    };
    // Limited as in [`write_out`]: a stuck transmitter must not hold up the probe for ever. The
    // module then stays unnamed, and is listened to all the same.
    let _ = with_timeout(Duration::from_millis(FLUSH_MS), async {
        let mut cmd: heapless::Vec<u8, 24> = heapless::Vec::new();
        for q in QUERIES {
            if nmea_command(q, &mut cmd) {
                let _ = uart.write_async(&cmd).await;
            }
        }
        let _ = uart.write_async(&UBX_MON_VER).await;
        let _ = uart.flush_async().await;
    })
    .await;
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
    let ublox = ubx.version().is_some();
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
    ublox
}

/// Reads from `uart` until `done` says so for a byte, or `ms` pass. True when `done` did. Only
/// the bench builds listen after a wake or a configuration.
#[cfg(feature = "verbose-logs")]
async fn listen(uart: &mut Uart<'_, Async>, ms: u64, done: &mut dyn FnMut(u8) -> bool) -> bool {
    let mut buf = [0u8; 64];
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left == Duration::from_ticks(0) {
            return false;
        }
        let Ok(r) = with_timeout(left, uart.read_async(&mut buf)).await else {
            return false;
        };
        if buf[..r.unwrap_or(0)].iter().any(|&b| done(b)) {
            return true;
        }
    }
}

/// Wakes a u-blox module from standby (with `step`) and sets it to 1 Hz with only `GGA` and
/// `RMC` in its RAM layer. The bench builds check the answer (two tries) and log it.
async fn configure(uart: &mut Uart<'_, Async>, step: WakeStep) {
    if step == WakeStep::WakeThenConfigure {
        write_out(uart, &GPS_WAKE).await;
        // The bench builds time the wake by the module's first sentence; the others give it time.
        #[cfg(feature = "verbose-logs")]
        {
            let t0 = Instant::now();
            let mut lines = Lines::new();
            let up = listen(uart, WAKE_MS, &mut |b| {
                lines.feed(b).and_then(checked_body).is_some()
            })
            .await;
            if up {
                info!(
                    "gps: awake, first sentence after {} ms",
                    t0.elapsed().as_millis()
                );
            } else {
                warn!("gps: no sentence {WAKE_MS} ms after the wake");
            }
        }
        #[cfg(not(feature = "verbose-logs"))]
        Timer::after_millis(WAKE_SETTLE_MS).await;
    }
    // The bench builds keep `GSV` for their sky summary.
    let cfg = ubx_valset_nmea(cfg!(feature = "verbose-logs"));
    // The module is up (it answered the probe, or had time to wake): the frame goes once. Only
    // the bench builds wait for its answer, with a second try, to log it; the images for use stay
    // smaller without the wait.
    #[cfg(not(feature = "verbose-logs"))]
    write_out(uart, &cfg).await;
    #[cfg(feature = "verbose-logs")]
    {
        for _ in 0..2 {
            write_out(uart, &cfg).await;
            let mut scan = AckScan::default();
            let mut answer = None;
            listen(uart, ACK_MS, &mut |b| {
                answer = scan.feed(b);
                answer.is_some()
            })
            .await;
            match answer {
                Some(true) => {
                    info!("gps: set to 1 Hz, GGA and RMC only (RAM)");
                    return;
                }
                Some(false) => {
                    warn!("gps: the module refused the 1 Hz configuration (NAK)");
                    return;
                }
                None => {}
            }
        }
        warn!("gps: no answer to the 1 Hz configuration");
    }
}

/// The module and what is known of it.
struct Link {
    hw: GpsHw,
    /// The speed found by [`detect`], or the probes missed so far.
    detection: Detection,
    /// The u-blox module's standby.
    power: GpsPower,
}

impl Link {
    /// Finds the module's speed and make ([`detect`], [`identify_module`]); logs once when the
    /// last probe at boot missed.
    async fn probe(&mut self) {
        let found = detect(&mut self.hw).await;
        if let Some(b) = found {
            let ublox = identify_module(&mut self.hw, b).await;
            self.power.found(ublox);
        }
        if self.detection.record(found) {
            warn!(
                "gps: no NMEA on GPIO44 at {:?} baud after {} probes; probing again when the \
                 GPS is switched on",
                BAUDS, BOOT_PROBES
            );
        }
    }

    /// Puts the u-blox module into software standby and listens that it falls silent; asks again,
    /// up to [`STANDBY_TRIES`] times, if it does not. `wanted` (the GPS is switched on again) ends
    /// the listening, never a frame. The module then counts as asleep, so it gets the wake bytes
    /// and the time to start, which an awake one takes as well.
    async fn standby(&mut self, wanted: &Handover<()>) {
        let baud = self.detection.baud();
        for _ in 0..STANDBY_TRIES {
            let sent = send(&mut self.hw, baud, &UBX_PMREQ_STANDBY).await;
            self.power.standby_sent(sent);
            if !sent {
                info!("gps: standby command not sent");
                continue;
            }
            Timer::after_millis(standby_settle_ms(baud)).await;
            match select(quiet(&mut self.hw, baud), wanted.wait()).await {
                Either::First(true) => {
                    info!("gps: standby, silent");
                    return;
                }
                Either::First(false) => {
                    self.power.still_sending();
                    info!("gps: still sending after the standby command");
                }
                Either::Second(()) => return,
            }
        }
    }
}

/// Hands a value from one part of the GPS task to the other.
type Handover<T> = Signal<CriticalSectionRawMutex, T>;

/// What the duty cycle ([`Port`]) and the standby ([`Handovers::standbys`]) pass each other. em-app's
/// `power_off` is not async, so the standby, which waits for the module, runs beside the duty
/// cycle and has the [`Link`] meanwhile.
struct Handovers {
    /// From the duty cycle: put this module into standby.
    off: Handover<Link>,
    /// Back from the standby.
    back: Handover<Link>,
    /// The duty cycle waits for the module: cut the listening short.
    wanted: Handover<()>,
}

impl Handovers {
    /// Runs the standbys that [`Port`] asks for.
    async fn standbys(&self) -> ! {
        loop {
            let mut link = self.off.wait().await;
            link.standby(&self.wanted).await;
            self.back.signal(link);
        }
    }
}

/// The [`Link`] as a [`GpsPort`]; `None` while the standby has it.
struct Port<'h> {
    link: Option<Link>,
    hand: &'h Handovers,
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

impl GpsPort for Port<'_> {
    type Rx<'a>
        = Rx<'a>
    where
        Self: 'a;

    async fn power_on(&mut self) -> Rx<'_> {
        let link = match self.link.take() {
            Some(l) => l,
            None => {
                self.hand.wanted.signal(());
                self.hand.back.wait().await
            }
        };
        let link = self.link.insert(link);
        // Nothing heard at boot: a module that answers late is found here (within em-app's 10 s).
        if link.detection.probe_at_switch_on() {
            link.probe().await;
        }
        let step = link.power.switch_on();
        match open(&mut link.hw, link.detection.baud(), true) {
            Some(mut uart) => {
                if step != WakeStep::Nothing {
                    configure(&mut uart, step).await;
                }
                Rx {
                    uart,
                    #[cfg(feature = "verbose-logs")]
                    log: bench::Tally::new(),
                }
            }
            // esp-hal refused a speed of `BAUDS` (logged by `open`): that does not get better,
            // and nothing else uses UART1. The GPS task stops here; the node runs on without it.
            None => core::future::pending().await,
        }
    }

    /// No supply switch: the UART closed with the [`Rx`]. A u-blox module goes into software
    /// standby ([`Link::standby`], beside the duty cycle); any other keeps running.
    fn power_off(&mut self) {
        if let Some(link) = self.link.take_if(|l| l.power.switch_off()) {
            // A `wanted` left over from the last standby must not cut this one short.
            self.hand.wanted.reset();
            self.hand.off.signal(link);
        }
    }
}

/// Runs em-app's GPS duty cycle over the T-Deck's UART1. Spawn it on the radio executor.
#[embassy_executor::task]
pub async fn gps_task(hw: GpsHw) -> ! {
    // Present from the start, as a module counts until em-app's own check has heard none: the
    // switches on the device ask for that, and must not be lost while the probe runs.
    em_app::gps::mark_present();
    let mut link = Link {
        hw,
        detection: Detection::new(),
        power: GpsPower::new(),
    };
    // Before the duty cycle, at most [`BOOT_PROBES`] times (about 4.5 s each without a
    // module): a GPS that is off from boot can only be put into standby once the port knows that
    // it is a u-blox.
    while link.detection.probe_at_boot() {
        link.probe().await;
    }
    let hand = Handovers {
        off: Signal::new(),
        back: Signal::new(),
        wanted: Signal::new(),
    };
    let mut port = Port {
        link: Some(link),
        hand: &hand,
    };
    // The duty cycle starts from "off" and calls `power_off` only at a change, so a GPS that is
    // off from boot goes into standby here.
    if !em_app::gps::state().on {
        port.power_off();
    }
    match select(em_app::gps::run(port, CAPS), hand.standbys()).await {
        Either::First(never) | Either::Second(never) => never,
    }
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

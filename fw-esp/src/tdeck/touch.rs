//! The T-Deck's GT911 capacitive touch controller (absent on the original T-Deck).
//!
//! It shares I2C0 with the keyboard, so [`Touch`] does not own the bus: the input task lends it
//! to [`Touch::poll`] on every keyboard tick (15 ms, one 1-byte
//! status read, 0.5 ms at 100 kHz; a point read and the clear only when a frame is ready). Polling
//! stays cheap and needs no reliance on the interrupt line (GPIO16), which is an input except
//! around the sleep.
//!
//! While the screen is off the controller sleeps ([`Touch::sleep`], [`Touch::wake`]; Goodix GT911
//! Programming Guide, "Sleep mode and wakeup"): INT is driven low, then 0x05 goes to the command
//! register 0x8040; to wake, INT is driven high for 2 to 5 ms and released, at least 58 ms after
//! the sleep. It is not polled while asleep, so a touch does not wake the screen. A pulse can be
//! missed, so the controller counts as awake only once it answers a read, and is pulsed again
//! until it does ([`TouchSleep`]).
//!
//! Registers (16-bit big-endian addresses): 0x8140 product ID ("911"), 0x8144 firmware version,
//! 0x814E status (bit 7 buffer ready, low nibble the point count; write 0 to clear), 0x814F the
//! first point (track id, x, y, size). Single point. Mapping and phases: [`crate::pure::touch`].

use em_ui::{InputEvent, TouchPhase};
use embassy_time::{Duration, with_timeout};
use esp_hal::Blocking;
use esp_hal::gpio::{Flex, Input, Level, OutputConfig};
use esp_hal::i2c::master::{Error as I2cError, I2c};
use log::{debug, info};

use super::input;

use crate::pure::tdeck_power::{GT911_SLEEP, GT911_WAKE_PULSE_MS, TouchSleep};
use crate::pure::touch::{Event, Phase, Tracker, parse_point, parse_status, to_screen};

/// The controller's addresses, in probe order (0x14 when INT was high at its reset).
pub const ADDRS: [u8; 2] = [0x5D, 0x14];

const REG_PRODUCT_ID: u16 = 0x8140;
const REG_STATUS: u16 = 0x814E;
const REG_POINT: u16 = 0x814F;
/// Clears [`REG_STATUS`], so the controller fills its buffer again.
const CLEAR_STATUS: [u8; 3] = [0x81, 0x4E, 0];

/// A touch event in screen coordinates (x 0..320 left to right, y 0..240 top to bottom).
pub type TouchEvent = Event;

/// How long after the start the probe retries every [`PROBE_FAST_MS`] (the controller may be
/// slow to come up behind the power rail).
const PROBE_FAST_WINDOW_MS: u64 = 1000;
/// The probe interval during the first [`PROBE_FAST_WINDOW_MS`].
const PROBE_FAST_MS: u64 = 100;
/// The probe interval after that, while no controller has answered.
const PROBE_SLOW_MS: u64 = 3000;
/// How long a Down or Up waits for room in the input queue before it is dropped.
const SEND_TIMEOUT_MS: u64 = 250;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Looking for the controller.
    Absent,
    /// Found at this address.
    Active(u8),
    /// Something else answered (another GT9xx): never used.
    Disabled,
}

/// The touch controller.
#[derive(Debug)]
pub struct Touch {
    state: State,
    start_ms: u64,
    next_probe_ms: u64,
    tracker: Tracker,
    errors: u32,
    /// Whether the found controller sleeps, or has yet to answer a wake.
    sleep: TouchSleep,
    /// The interrupt line: an input, driven only around the sleep.
    int: Flex<'static>,
}

/// The GT911's wake pulse: INT driven high for [`GT911_WAKE_PULSE_MS`], then released (an input
/// again). Blocking, so no other task of this executor stretches it past the 5 ms of the
/// Programming Guide; interrupts still can, the radio's executor among them. The caller checks
/// that the controller answers and pulses again if not.
fn pulse_int(int: &mut Flex<'static>) {
    int.set_level(Level::High);
    int.set_output_enable(true);
    embassy_time::block_for(Duration::from_millis(GT911_WAKE_PULSE_MS));
    int.set_output_enable(false);
}

/// Reads `buf.len()` bytes from the 16-bit register `reg`.
fn read_reg(
    bus: &mut I2c<'static, Blocking>,
    addr: u8,
    reg: u16,
    buf: &mut [u8],
) -> Result<(), I2cError> {
    bus.write_read(addr, &reg.to_be_bytes(), buf)
}

impl Touch {
    /// A driver that has not looked for the controller yet; [`Touch::poll`] does, at `now_ms`.
    /// The original T-Deck has no touch panel: the search is then a few NACKs every few seconds.
    pub fn new(int: Input<'static>, now_ms: u64) -> Self {
        let mut int = int.into_flex();
        int.apply_output_config(&OutputConfig::default());
        Self {
            state: State::Absent,
            start_ms: now_ms,
            next_probe_ms: now_ms,
            tracker: Tracker::new(),
            errors: 0,
            sleep: TouchSleep::Awake,
            int,
        }
    }

    /// Puts a found controller to sleep (the screen is off), unless it sleeps already: INT low,
    /// then the sleep command. INT stays driven low while it sleeps. A failed write leaves an awake
    /// controller awake and polled; one that had not answered its last wake may be either
    /// ([`TouchSleep::Unsure`]), so INT stays low and it is not polled. The input task calls it on
    /// every tick while the screen is off, so a failed write is tried again, and a controller
    /// found only then sleeps too.
    pub fn sleep(&mut self, bus: &mut I2c<'static, Blocking>, now_ms: u64) {
        let State::Active(addr) = self.state else {
            return;
        };
        if !self.sleep.sleep_due(now_ms) {
            return;
        }
        self.int.set_level(Level::Low);
        self.int.set_output_enable(true);
        let sent = bus.write(addr, &GT911_SLEEP);
        self.sleep.sleep_sent(sent.is_ok(), now_ms);
        match sent {
            Ok(()) => {
                self.tracker = Tracker::new();
                debug!("touch: asleep");
            }
            Err(e) => {
                if self.sleep == TouchSleep::Awake {
                    self.int.set_output_enable(false);
                }
                debug!("touch: sleep command failed: {e:?}");
            }
        }
    }

    /// Starts to wake a sleeping controller (the screen is on): one wake pulse, once the shortest
    /// sleep has passed. The input task calls it on every tick while the screen is on; from the
    /// pulse on, [`Touch::poll`] checks that the controller answers.
    pub fn wake(&mut self, now_ms: u64) {
        if self.sleep.wake(now_ms) {
            pulse_int(&mut self.int);
        }
    }

    /// After a wake pulse: one read of the product ID (zeros while the controller comes up). Once
    /// it is right, clearing the stale frame, which would be a phantom touch, ends the sleep;
    /// after several failures the pulse is sent again.
    fn check_wake(&mut self, bus: &mut I2c<'static, Blocking>, addr: u8) {
        let mut id = [0u8; 3];
        if read_reg(bus, addr, REG_PRODUCT_ID, &mut id).is_ok()
            && &id == b"911"
            && bus.write(addr, &CLEAR_STATUS).is_ok()
        {
            self.sleep.answered();
            debug!("touch: awake");
        } else if self.sleep.no_answer() {
            debug!("touch: no answer to the wake, pulsing again");
            pulse_int(&mut self.int);
        }
    }

    /// One look at each of [`ADDRS`]: reads the product ID and, for a GT911, the firmware version.
    fn probe(&mut self, bus: &mut I2c<'static, Blocking>, now_ms: u64) {
        let fast = now_ms.saturating_sub(self.start_ms) < PROBE_FAST_WINDOW_MS;
        self.next_probe_ms = now_ms + if fast { PROBE_FAST_MS } else { PROBE_SLOW_MS };
        // A restart of the chip does not reset the controller: a previous run may have left it
        // asleep, and it would not answer. The pulse is harmless to an awake one, and each probe
        // repeats it, so one missed pulse only costs the next probe interval.
        pulse_int(&mut self.int);
        for addr in ADDRS {
            // Product ID (4 ASCII bytes) and the firmware version (2 bytes, little endian).
            let mut b = [0u8; 6];
            if read_reg(bus, addr, REG_PRODUCT_ID, &mut b).is_err() {
                continue;
            }
            // A controller that is just waking up answers with zeros: not ready, not another chip.
            if b[..3] == [0; 3] {
                continue;
            }
            if &b[..3] != b"911" {
                info!(
                    "touch: 0x{addr:02x} answers with id {:02x?}, not a GT911: touch disabled",
                    &b[..4]
                );
                self.state = State::Disabled;
                return;
            }
            info!(
                "touch: GT911 at 0x{addr:02x}, firmware 0x{:04x}, INT {}",
                u16::from_le_bytes([b[4], b[5]]),
                if self.int.is_high() { "high" } else { "low" },
            );
            // A stale frame from before the probe would be a phantom touch.
            let _ = bus.write(addr, &CLEAR_STATUS);
            self.state = State::Active(addr);
            return;
        }
        // Once, when the fast window has passed without an answer.
        if !fast && now_ms.saturating_sub(self.start_ms) < PROBE_FAST_WINDOW_MS + PROBE_SLOW_MS {
            info!("touch: no GT911 at 0x5d or 0x14; looking again every {PROBE_SLOW_MS} ms");
        }
    }

    /// Reads one frame if the controller has one and returns the event it makes, if any. Call
    /// every poll tick with the time in milliseconds. A bus error is logged (the first at INFO)
    /// and ends the poll without an event.
    pub fn poll(&mut self, bus: &mut I2c<'static, Blocking>, now_ms: u64) -> Option<TouchEvent> {
        let State::Active(addr) = self.state else {
            if self.state == State::Absent && now_ms >= self.next_probe_ms {
                self.probe(bus, now_ms);
            }
            return None;
        };
        match self.sleep {
            TouchSleep::Awake => {}
            TouchSleep::Asleep(_) | TouchSleep::Unsure(_) => return None,
            TouchSleep::Waking { .. } => {
                self.check_wake(bus, addr);
                return None;
            }
        }
        match self.read_frame(bus, addr) {
            Ok(Some(sample)) => self.tracker.update(sample, now_ms),
            Ok(None) => self.tracker.idle(now_ms),
            Err(e) => {
                self.errors = self.errors.wrapping_add(1);
                if self.errors == 1 {
                    info!("touch: read failed: {e:?}");
                } else {
                    debug!("touch: read failed: {e:?}");
                }
                self.tracker.idle(now_ms)
            }
        }
    }

    /// `Ok(None)`: no new frame. `Ok(Some(None))`: a frame with no finger. `Ok(Some(Some(p)))`:
    /// a frame with the finger at screen position `p`.
    fn read_frame(
        &mut self,
        bus: &mut I2c<'static, Blocking>,
        addr: u8,
    ) -> Result<Option<Option<(u16, u16)>>, I2cError> {
        let mut status = [0u8; 1];
        read_reg(bus, addr, REG_STATUS, &mut status)?;
        let (ready, count) = parse_status(status[0]);
        if !ready {
            return Ok(None);
        }
        let mut sample = None;
        if count > 0 {
            let mut p = [0u8; 5];
            read_reg(bus, addr, REG_POINT, &mut p)?;
            sample = parse_point(&p).map(|(x, y)| to_screen(x, y));
        }
        // The controller overwrites its buffer only after the flag is cleared.
        bus.write(addr, &CLEAR_STATUS)?;
        Ok(Some(sample))
    }
}

/// Hands a touch event to the UI task through [`input::INPUT`] (coordinates only in the log).
/// A Move may be dropped when the queue is full (the next one replaces it); a Down or Up waits
/// up to [`SEND_TIMEOUT_MS`] for room, because losing one leaves a gesture open or unstarted.
pub async fn emit(ev: TouchEvent) {
    debug!("touch: {:?} x={} y={}", ev.phase, ev.x, ev.y);
    let phase = match ev.phase {
        Phase::Down => TouchPhase::Down,
        Phase::Move => TouchPhase::Move,
        Phase::Up => TouchPhase::Up,
    };
    let msg = InputEvent::Touch {
        x: ev.x,
        y: ev.y,
        phase,
    };
    if ev.phase == Phase::Move {
        if !input::queue(msg) {
            debug!("touch: queue full, move dropped");
        }
        return;
    }
    let wait = with_timeout(
        Duration::from_millis(SEND_TIMEOUT_MS),
        input::INPUT.send(msg),
    );
    if wait.await.is_err() {
        info!("touch: queue full, {:?} dropped", ev.phase);
    } else {
        #[cfg(feature = "lua-apps")]
        input::made();
    }
}

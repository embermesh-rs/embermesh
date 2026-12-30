//! QA: the restart of a radio chip, with faults injected at every bus transaction of every state.
//!
//! The simulated chips here are stricter than those of the other tests. They take time (BUSY, CAD,
//! airtime), and a chip that was reset behaves like one: BUSY is high while it boots, its TCXO is off
//! so that neither RX, CAD nor TX start, its IRQ line is not routed, and its registers and settings
//! are the reset values. Each transmission is recorded with the settings the chip had when it began.
//! A chip without power answers with a constant byte and ignores NRESET.
//!
//! The sweeps over every transaction take minutes each and are ignored by default; what they found has
//! a short test of its own, and some run by default at every eleventh transaction. All of them:
//! `cargo test -p em-radio --test qa_radio_health -- --ignored --nocapture`. `QA_STRIDE=7` takes every
//! seventh transaction, `QA_SEEDS=20` that many random runs per chip, and `QA_TRACE=1` prints every
//! transaction.
//!
//! Known limits, which the sweeps leave out ([`known_limit`]) or do not try: a reset between the last
//! check and SetTx, BUSY stuck right after SetCad (the frame can go out twice), one failed transfer
//! within an AGC reset or a recalibration (a restart that was not needed), one flipped bit in a register
//! that is read, changed and written back, a data line stuck at a byte in which an LR chip says that it
//! receives, a bus that is dead, or a reset, at some moments of an LR2021's setup, and an IRQ line of
//! an SX126x or LR1110 that is still high when the service waits for it again in reception: the node
//! takes the empty read for a broken line and stops receiving until its recovery.
#![allow(missing_docs)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::Debug;
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use em_radio::cad::CadConfig;
use em_radio::lr1110::{Lr1110, Lr1110Config, Lr1110Pins};
use em_radio::lr2021::{Lr2021, Lr2021Config, Lr2021Pins};
use em_radio::sx126x::{NoPin, Sx126x, Sx126xPins};
use em_radio::{
    LoRaChip, LoraChipKind, LoraHwCaps, ModemConfig, PaMode, RadioControl, RadioEvent, RadioFault,
    RadioPort, RadioShared, RadioWake, Tcxo, radio_split, time_on_air_ms,
};
use embassy_futures::select::{Either, select};
use embassy_futures::{block_on, yield_now};
use embassy_time::{Duration, Instant, MockDriver, Timer};
use embedded_hal::digital::{ErrorType, InputPin, OutputPin};
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::{self, Operation, SpiDevice};
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::radio::{Radio, TxOutcome};

type Pin<T = ()> = Result<T, core::convert::Infallible>;

/// Bus transactions within one millisecond that mean the service spins.
const SPIN: u32 = 3_000;

// ------------------------------------------------------------------------------------------- chip

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum Kind {
    Sx1262,
    Lr1110,
    Lr2021,
}
use Kind::{Lr1110 as L11, Lr2021 as L20, Sx1262 as SX};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Sleep,
    Standby,
    Xosc,
    Fs,
    Rx,
    Tx,
    Cad,
}

#[derive(Clone, Copy)]
enum Ev {
    TxDone,
    RxDone,
    Preamble,
    Header,
    CadDone,
    CadDetected,
    Timeout,
    Error,
}

/// Settings by opcode, SX126x registers by address with bit 16 set.
type Conf = BTreeMap<u32, Vec<u8>>;
const REG: u32 = 0x1_0000;
const PRAM: u32 = 0x2_0000;

/// One transmission.
#[derive(Debug, Clone)]
struct Air {
    start: u64,
    end: u64,
    payload: Vec<u8>,
    conf: Conf,
    whole: bool,
}

#[derive(Debug, Clone)]
struct Incoming {
    start: u64,
    header: u64,
    end: u64,
    payload: Vec<u8>,
    /// The RX entry that locked on to it.
    locked: Option<u32>,
    header_seen: bool,
}

struct Core {
    kind: Kind,
    tcxo: bool,
    mode: Mode,
    conf: Conf,
    regs: HashMap<u16, u8>,
    irq: u32,
    errors: u16,
    cmd_status: u8,
    pending: Option<(u16, Vec<u8>)>,
    busy_until: u64,
    /// The chip works on the last command: BUSY is high until somebody waits for it.
    working: bool,
    /// The level of the IRQ line when the last command came. One that clears the cause lowers the
    /// line only when BUSY falls.
    line: bool,
    /// LR chips: the cause of the last start, as their status names it.
    cause: u8,
    /// NRESET is low.
    held: bool,
    /// Without power until then, with MISO and BUSY at these levels.
    off: Option<(u64, u8, bool)>,
    cad_end: u64,
    cad_tx: bool,
    tx_end: u64,
    rx_deadline: Option<u64>,
    rx_gen: u32,
    /// Duty cycle: its start, RX time and sleep time.
    dc: Option<(u64, u64, u64)>,
    dc_slept: bool,
    tx_buf: Vec<u8>,
    rx_buf: Vec<u8>,
    frame: Option<Incoming>,
    /// Frames the chip received in full.
    delivered: Vec<Vec<u8>>,
    channel_busy: bool,
    rssi: u8,
    dither: u8,
    air: Vec<Air>,
    pulses: u32,
    /// BUSY times as the datasheet gives them, times this.
    slow: u64,
}

fn us() -> u64 {
    Instant::now().as_micros()
}

impl Core {
    fn new(kind: Kind, tcxo: bool) -> Self {
        let mut c = Core {
            kind,
            tcxo,
            mode: Mode::Standby,
            conf: Conf::new(),
            regs: HashMap::new(),
            irq: 0,
            errors: 0,
            cmd_status: 0,
            pending: None,
            busy_until: 0,
            working: false,
            line: false,
            cause: 0,
            held: false,
            off: None,
            cad_end: 0,
            cad_tx: false,
            tx_end: 0,
            rx_deadline: None,
            rx_gen: 0,
            dc: None,
            dc_slept: false,
            tx_buf: Vec::new(),
            rx_buf: Vec::new(),
            frame: None,
            delivered: Vec::new(),
            channel_busy: false,
            rssi: 220,
            dither: 0,
            air: Vec::new(),
            pulses: 0,
            slow: 1,
        };
        c.power_on();
        c
    }

    /// What any reset leaves.
    fn power_on(&mut self) {
        self.off = None;
        self.leave();
        self.mode = Mode::Standby;
        self.conf.clear();
        self.regs.clear();
        for (a, v) in [
            (0x08E7, 0x18),
            (0x0740, 0x14),
            (0x0741, 0x24),
            (0x0736, 0x0D),
            (0x0889, 0x01),
            (0x08D8, 0xC8),
            (0x08AC, 0x94),
            (0x08A3, 0x20),
            (0x076B, 0x10),
        ] {
            self.regs.insert(a, v);
        }
        for (i, b) in b"SX1261 V2D 2D02\0".iter().enumerate() {
            self.regs.insert(0x0320 + i as u16, *b);
        }
        self.irq = 0;
        self.pending = None;
        self.working = false;
        self.line = false;
        // Power-on or brown-out.
        self.cause = 1;
        self.cmd_status = 1;
        // The oscillator was tried without its TCXO.
        self.errors = if self.tcxo { self.xosc_error() } else { 0 };
        let boot = match self.kind {
            SX => 3_500,
            L11 => 200_000,
            L20 => 5_000,
        };
        self.busy_until = us() + boot * self.slow;
        self.tx_buf.clear();
        self.rx_buf.clear();
    }

    fn xosc_error(&self) -> u16 {
        if self.kind == L20 { 1 } else { 1 << 5 }
    }

    fn unpowered(&mut self) -> Option<(u8, bool)> {
        let (until, miso, busy) = self.off?;
        if us() >= until {
            self.power_on();
            return None;
        }
        Some((miso, busy))
    }

    fn cut_power(&mut self, ms: u64, miso: u8, busy: bool) {
        self.leave();
        self.irq = 0;
        self.off = Some((us() + ms * 1000, miso, busy));
    }

    fn nreset(&mut self, high: bool) {
        if !high {
            self.pulses += 1;
        }
        self.held = !high;
        if self.unpowered().is_none() {
            self.power_on();
            self.cause = 2;
        }
    }

    fn bit(&self, ev: Ev) -> u32 {
        let i = match ev {
            Ev::TxDone => [0, 2, 19],
            Ev::RxDone => [1, 3, 18],
            Ev::Preamble => [2, 4, 5],
            Ev::Header => [4, 5, 6],
            Ev::CadDone => [7, 8, 20],
            Ev::CadDetected => [8, 9, 7],
            Ev::Timeout => [9, 10, 21],
            Ev::Error => [31, 23, 16],
        };
        1 << i[self.kind as usize]
    }

    fn raise(&mut self, ev: Ev) {
        let bit = self.bit(ev);
        if self.kind == SX {
            let on = self.conf.get(&0x08).map_or(0, |a| be(&a[..2]));
            self.irq |= bit & on;
        } else {
            self.irq |= bit;
        }
    }

    fn dio(&mut self) -> bool {
        self.tick();
        if self.held || self.off.is_some() {
            return false;
        }
        // In reception, the LR2021 only: see the top of this file.
        let lags = self.kind == L20 || self.mode == Mode::Tx;
        self.irq_pending() || lags && self.line && (self.working || us() < self.busy_until)
    }

    /// An IRQ that is routed to the line.
    fn irq_pending(&self) -> bool {
        let mask = match self.kind {
            SX => self.conf.get(&0x08).map_or(0, |a| be(&a[2..4])),
            L11 => self.conf.get(&0x0113).map_or(0, |a| be(&a[..4])),
            // The pin has to be made an IRQ output first.
            L20 if self.conf.contains_key(&(0x0112 << 8 | 8)) => {
                self.conf.get(&0x0115).map_or(0, |a| be(&a[1..5]))
            }
            L20 => 0,
        };
        self.irq & mask != 0
    }

    fn busy(&mut self) -> bool {
        self.tick();
        if let Some((_, busy)) = self.unpowered() {
            return busy;
        }
        self.held
            || self.mode == Mode::Sleep
            || self.asleep()
            || us() < self.busy_until
            || self.working
    }

    /// In the sleep phase of a duty cycle.
    fn asleep(&mut self) -> bool {
        let Some((from, rx, sleep)) = self.dc else {
            return false;
        };
        if self.locked() || us() < from {
            return false;
        }
        let asleep = (us() - from) % (rx + sleep) >= rx;
        if asleep && !self.dc_slept {
            self.dc_slept = true;
            self.warm_sleep();
        }
        asleep
    }

    /// A warm sleep of the SX126x loses the registers that are kept only by the retention list. It
    /// keeps the others, as the driver's authors measured for OCP.
    fn warm_sleep(&mut self) {
        if self.kind != SX {
            return;
        }
        let at = |i: u16| *self.regs.get(&(0x029F + i)).unwrap_or(&0);
        let listed: Vec<u16> = (0..u16::from(at(0)).min(4))
            .map(|i| u16::from_be_bytes([at(1 + 2 * i), at(2 + 2 * i)]))
            .collect();
        self.regs
            .retain(|a, _| listed.contains(a) || !matches!(a, 0x08AC | 0x0889));
        if !listed.contains(&0x08A3) {
            self.regs.insert(0x08A3, 0x20);
        }
    }

    fn locked(&self) -> bool {
        self.frame
            .as_ref()
            .is_some_and(|f| f.locked == Some(self.rx_gen))
    }

    fn lora(&self) -> bool {
        let (op, lora) = match self.kind {
            SX => (0x8A, 1),
            L11 => (0x020E, 2),
            L20 => (0x0207, 0),
        };
        self.conf.get(&op).is_some_and(|a| a[0] == lora)
    }

    fn oscillator(&self) -> bool {
        let op = match self.kind {
            SX => 0x97,
            L11 => 0x0117,
            L20 => 0x0120,
        };
        !self.tcxo || self.conf.contains_key(&op)
    }

    /// Ends whatever runs.
    fn leave(&mut self) {
        if self.mode == Mode::Tx
            && let Some(a) = self.air.last_mut()
            && !a.whole
        {
            a.end = us();
        }
        self.dc = None;
        self.rx_deadline = None;
        self.rx_gen += 1;
    }

    /// The oscillator starts, or the command fails and the chip stays in standby.
    fn start(&mut self, mode: Mode) -> bool {
        let warm = matches!(self.mode, Mode::Xosc | Mode::Fs);
        self.leave();
        if !self.oscillator() {
            self.mode = Mode::Standby;
            self.errors |= self.xosc_error();
            self.cmd_status = if self.kind == SX { 5 } else { 0 };
            if self.kind != SX {
                self.raise(Ev::Error);
            }
            return false;
        }
        let wait = if warm || !self.tcxo { 200 } else { 5_200 };
        self.busy_until = us() + wait * self.slow;
        self.mode = mode;
        true
    }

    fn modem(&self) -> Option<ModemConfig> {
        let a = self.conf.get(&match self.kind {
            SX => 0x8B,
            L11 => 0x020F,
            L20 => 0x0220,
        })?;
        let (sf, bw, cr) = match self.kind {
            L20 => (a[0] >> 4, a[0] & 15, a[1] >> 4),
            _ => (a[0], a[1], a[2]),
        };
        let bw_hz = match bw {
            3 => 62_500,
            4 => 125_000,
            5 => 250_000,
            _ => 500_000,
        };
        let p = self.conf.get(&match self.kind {
            SX => 0x8C,
            L11 => 0x0210,
            L20 => 0x0221,
        })?;
        Some(ModemConfig {
            sf,
            bw_hz,
            cr: cr + 4,
            preamble_len: be(&p[..2]) as u16,
            ..modem(8)
        })
    }

    fn send(&mut self, start: u64) {
        if WEAK.get() {
            return self.power_on();
        }
        let len = match self.kind {
            SX => self.conf.get(&0x8C).map(|a| a[3]),
            L11 => self.conf.get(&0x0210).map(|a| a[3]),
            L20 => self.conf.get(&0x0221).map(|a| a[2]),
        };
        let mut payload = self.tx_buf.clone();
        payload.resize(usize::from(len.unwrap_or(0)), 0);
        if self.kind == L20 {
            self.tx_buf.clear();
        }
        let ms = self
            .modem()
            .filter(|_| self.lora())
            .map_or(50, |m| time_on_air_ms(&m, payload.len()));
        self.tx_end = start + u64::from(ms) * 1000;
        self.air.push(Air {
            start,
            end: self.tx_end,
            payload,
            conf: self.tx_view(),
            whole: false,
        });
        self.mode = Mode::Tx;
    }

    fn fallback(&self) -> Mode {
        match self.conf.get(&0x93) {
            Some(a) if self.kind == SX && a[0] == 0x40 => Mode::Fs,
            _ => Mode::Standby,
        }
    }

    /// Everything that happened since the last look.
    fn tick(&mut self) {
        if self.unpowered().is_some() || self.held {
            return;
        }
        let now = us();
        if self.mode == Mode::Cad && now >= self.cad_end {
            let heard = self.channel_busy
                || self
                    .frame
                    .as_ref()
                    .is_some_and(|f| f.start <= self.cad_end && f.end > self.cad_end);
            self.raise(Ev::CadDone);
            if heard {
                self.raise(Ev::CadDetected);
            }
            self.mode = Mode::Standby;
            if self.cad_tx && !heard {
                self.send(self.cad_end);
            }
        }
        if self.mode == Mode::Tx && now >= self.tx_end {
            self.air.last_mut().unwrap().whole = true;
            self.mode = self.fallback();
            self.raise(Ev::TxDone);
        }
        let hears = self.mode == Mode::Rx
            && self.lora()
            && self.modem().is_some()
            && now >= self.busy_until
            && !self.asleep();
        if let Some(mut f) = self.frame.take() {
            if hears && f.locked != Some(self.rx_gen) && now >= f.start && now < f.header {
                f.locked = Some(self.rx_gen);
                self.raise(Ev::Preamble);
            }
            let locked = f.locked == Some(self.rx_gen) && self.mode == Mode::Rx;
            if locked && now >= f.header && !f.header_seen {
                f.header_seen = true;
                self.raise(Ev::Header);
            }
            if now < f.end {
                self.frame = Some(f);
            } else if locked {
                self.rx_buf = f.payload.clone();
                self.delivered.push(f.payload);
                if self.dc.is_some() || self.rx_deadline.is_some() {
                    self.leave();
                    self.mode = self.fallback();
                }
                self.raise(Ev::RxDone);
            }
        }
        if self.mode == Mode::Rx && !self.locked() && self.rx_deadline.is_some_and(|d| now >= d) {
            self.leave();
            self.mode = self.fallback();
            self.raise(Ev::Timeout);
        }
    }

    fn incoming(&mut self, id: u16, preamble: u64, body: u64) {
        let start = us();
        self.frame = Some(Incoming {
            start,
            header: start + preamble * 1000,
            end: start + (preamble + body) * 1000,
            payload: payload(id | 0x8000),
            locked: None,
            header_seen: false,
        });
    }

    /// The settings a transmission depends on.
    fn tx_view(&self) -> Conf {
        let mut v = self.conf.clone();
        v.retain(|k, _| {
            !matches!(
                k,
                0x9F | 0x88 | 0x020D | 0x0227 | 0x0201 | 0x98 | 0x0111 | 0x0123 | 0x012A
            )
        });
        if self.kind == SX {
            for (a, mask) in [
                (0x08E7, 0xFF),
                (0x0740, 0xFF),
                (0x0741, 0xFF),
                (0x0736, 4),
                (0x0889, 4),
                (0x08D8, 0x1E),
            ] {
                let r = self.regs.get(&a).unwrap_or(&0) & mask;
                v.insert(REG | u32::from(a), vec![r]);
            }
        }
        v
    }

    /// The settings reception depends on, at rest.
    fn rx_view(&self) -> Conf {
        let mut v = self.conf.clone();
        v.retain(|k, _| {
            !matches!(k, 0x8E | 0x95 | 0x0211 | 0x0215 | 0x0202 | 0x0203)
                && !matches!(k, 0x9F | 0x98 | 0x0111 | 0x88 | 0x020D)
                && !(self.kind == L20 && *k == 0x0227)
        });
        if self.kind == L11 {
            // Off after a reset; the driver writes it only if it differs.
            v.entry(0x0227).or_insert(vec![0]);
        }
        if self.kind == SX {
            for a in [
                0x08E7, 0x0740, 0x0741, 0x0736, 0x0889, 0x08AC, 0x08A3, 0x089C, 0x089D, 0x08B9,
                0x08F5, 0x08F6,
            ] {
                let r = *self.regs.get(&a).unwrap_or(&0);
                v.insert(REG | u32::from(a), vec![r]);
            }
        }
        v
    }

    fn mode_code(&self) -> u8 {
        let i = match self.mode {
            Mode::Sleep => 0,
            Mode::Standby => 1,
            Mode::Xosc => 2,
            Mode::Fs => 3,
            Mode::Rx | Mode::Cad => 4,
            Mode::Tx => 5,
        };
        if self.kind == SX { i + 1 } else { i }
    }

    /// In -0.5 dBm.
    fn rssi_raw(&self) -> u8 {
        if self.mode == Mode::Rx {
            self.rssi - self.dither % 3
        } else {
            IDLE_RSSI.get()
        }
    }

    /// An NSS edge without a command.
    fn wake(&mut self) {
        self.tick();
        if self.mode == Mode::Sleep || self.asleep() {
            self.cause = 5;
            self.leave();
            self.mode = Mode::Standby;
            self.busy_until = us() + 500 * self.slow;
        }
    }

    /// One NSS window.
    fn window(&mut self, w: &[u8]) -> Vec<u8> {
        self.tick();
        if let Some((miso, _)) = self.unpowered() {
            return vec![miso; w.len()];
        }
        if self.held {
            return vec![0; w.len()];
        }
        if self.mode == Mode::Sleep || self.asleep() {
            self.wake();
            return vec![0xFF; w.len()];
        }
        if us() < self.busy_until || self.working {
            return vec![0xFF; w.len()];
        }
        self.working = true;
        self.line = self.irq_pending();
        if self.kind == SX {
            self.sx(w)
        } else {
            self.lr(w)
        }
    }

    fn sx(&mut self, w: &[u8]) -> Vec<u8> {
        let mut out = vec![self.mode_code() << 4 | self.cmd_status << 1; w.len()];
        let mut data = |from: usize, bytes: &[u8]| {
            for (i, b) in bytes.iter().enumerate() {
                if let Some(o) = out.get_mut(from + i) {
                    *o = *b;
                }
            }
        };
        let read = match w[0] {
            0x12 => {
                data(2, &(self.irq as u16).to_be_bytes());
                true
            }
            0x11 => {
                data(2, &[self.lora().into()]);
                true
            }
            0x13 => {
                data(2, &[self.rx_buf.len() as u8, 0]);
                true
            }
            0x14 => {
                data(2, &[160, 40, 160]);
                true
            }
            0x15 => {
                self.dither = self.dither.wrapping_add(1);
                data(2, &[self.rssi_raw()]);
                true
            }
            0x17 => {
                data(2, &self.errors.to_be_bytes());
                true
            }
            0x1D => {
                let a = u16::from_be_bytes([w[1], w[2]]);
                let v: Vec<u8> = (0..w.len().saturating_sub(4) as u16)
                    .map(|i| *self.regs.get(&(a + i)).unwrap_or(&0))
                    .collect();
                data(4, &v);
                true
            }
            0x1E => {
                data(3, &self.rx_buf.clone());
                true
            }
            0xC0 => true,
            _ => false,
        };
        if read {
            self.cmd_status = 1;
            return out;
        }
        self.cmd_status = 1;
        let a = &w[1..];
        match w[0] {
            0x84 => {
                self.leave();
                self.warm_sleep();
                if a[0] == 0 {
                    self.conf.clear();
                }
                self.mode = Mode::Sleep;
            }
            0x80 => {
                self.leave();
                let xosc = a[0] == 1 && self.oscillator();
                self.mode = if xosc { Mode::Xosc } else { Mode::Standby };
            }
            0x82 => {
                if self.start(Mode::Rx) {
                    let steps = u64::from(be(&a[..3]));
                    let end = self.busy_until + steps * 125 / 8;
                    self.rx_deadline = (steps != 0xFF_FFFF && steps != 0).then_some(end);
                }
            }
            0x94 => {
                if self.start(Mode::Rx) {
                    let t = |b: &[u8]| u64::from(be(b)) * 125 / 8;
                    self.dc = Some((self.busy_until, t(&a[..3]), t(&a[3..6])));
                    self.dc_slept = false;
                }
            }
            0xC5 => self.cad(self.conf.get(&0x88).is_some_and(|a| a[3] == 0x10)),
            0x83 => {
                if self.start(Mode::Tx) {
                    self.send(self.busy_until);
                }
            }
            0x02 => self.irq &= !be(&a[..2]),
            0x07 => self.errors = 0,
            0x89 => self.calibrate(),
            0x0E => self.tx_buf = a[1..].to_vec(),
            0x0D => {
                let r = u16::from_be_bytes([a[0], a[1]]);
                for (i, b) in a[2..].iter().enumerate() {
                    self.regs.insert(r + i as u16, *b);
                }
            }
            op => {
                if op == 0x95 {
                    // As measured on an SX1262.
                    self.regs.insert(0x08E7, 0x38);
                }
                if op == 0x98 {
                    self.busy_until = us() + 3_500 * self.slow;
                }
                self.conf.insert(op.into(), a.to_vec());
            }
        }
        out
    }

    fn cad(&mut self, then_tx: bool) {
        if !self.lora() || !self.start(Mode::Cad) {
            return;
        }
        let m = self.modem().unwrap_or(modem(8));
        self.cad_end = self.busy_until + 5 * (1u64 << m.sf) * 1_000_000 / u64::from(m.bw_hz);
        self.cad_tx = then_tx;
    }

    fn calibrate(&mut self) {
        self.busy_until = us() + 3_500 * self.slow;
        if !self.oscillator() {
            self.errors |= self.xosc_error();
        }
    }

    fn lr(&mut self, w: &[u8]) -> Vec<u8> {
        let lr20 = self.kind == L20;
        let stat = |c: &Core, status: u8| {
            let one = status << 1 | u8::from(c.irq != 0);
            let mode = if lr20 {
                c.mode_code()
            } else {
                c.mode_code() << 1 | 1
            };
            let two = c.cause << 4 | mode;
            let mut s = vec![one, two];
            s.extend(c.irq.to_be_bytes());
            s
        };
        let status = self.cmd_status;
        let fit = |mut v: Vec<u8>| {
            v.resize(w.len(), 0);
            v
        };
        if w[..2.min(w.len())].iter().all(|b| *b == 0) {
            return match self.pending.take() {
                Some((_, data)) => {
                    let mut s = stat(self, 3);
                    s.truncate(if lr20 { 2 } else { 1 });
                    s.extend(data);
                    fit(s)
                }
                None => fit(stat(self, status)),
            };
        }
        let out = fit(stat(self, status));
        let op = u16::from_be_bytes([w[0], w[1]]);
        let a = &w[2..];
        if lr20 && op == 0x0001 {
            let mut v = out[..2].to_vec();
            v.extend(self.rx_buf.drain(..a.len().min(self.rx_buf.len())));
            return fit(v);
        }
        self.pending = None;
        self.cmd_status = 2;
        let mut read = |v: &[u8]| self.pending = Some((op, v.to_vec()));
        match (self.kind, op) {
            (_, 0x0100) if CAUSE_STICKS.get() => {}
            (_, 0x0100) => self.cause = 0,
            (L11, 0x0101) => read(&[0x22, 1, 3, 7]),
            (L20, 0x0101) => read(&[1, 0x18]),
            (L11, 0x010D) | (L20, 0x0110) => read(&self.errors.to_be_bytes()),
            (L11, 0x010E) | (L20, 0x0111) => self.errors = 0,
            (L11, 0x010F) | (L20, 0x0122) => self.calibrate(),
            (_, 0x0114) if !lr20 => self.irq &= !be(&a[..4]),
            (L20, 0x0116) => self.irq &= !be(&a[..4]),
            (L20, 0x0117) => {
                read(&self.irq.to_be_bytes());
                self.irq = 0;
            }
            (L11, 0x011B) | (L20, 0x0127) => {
                self.leave();
                if a[0] & 3 == 0 {
                    self.conf.clear();
                }
                self.mode = Mode::Sleep;
            }
            (L11, 0x011C) | (L20, 0x0128) => {
                self.leave();
                self.mode = Mode::Standby;
            }
            (L11, 0x0203) => read(&[self.rx_buf.len() as u8, 0]),
            (L11, 0x0204) => read(&[0x50, 0xF6, 0x60]),
            (L11, 0x0230) => read(&[0x11]),
            (L11, 0x010A) => read(&self.rx_buf.clone()),
            (L20, 0x0212) => read(&(self.rx_buf.len() as u16).to_be_bytes()),
            (L20, 0x022A) => read(&[0x11, 0, 40, 80, 80, 0, 0, 0, 0]),
            (L11, 0x0205) | (L20, 0x020B) => {
                self.dither = self.dither.wrapping_add(1);
                let raw = self.rssi_raw() / (1 + u8::from(lr20));
                self.pending = Some((op, vec![raw, 0]));
            }
            (L11, 0x0109) => self.tx_buf = a.to_vec(),
            (L20, 0x0002) => self.tx_buf.extend(a),
            (L20, 0x011F) => self.tx_buf.clear(),
            (L20, 0x011E) | (L11, 0x010B) => {}
            (L11, 0x0209) | (L20, 0x020C) => {
                if self.start(Mode::Rx) {
                    let steps = u64::from(be(&a[..3]));
                    let end = self.busy_until + steps * 1_000_000 / 32_768;
                    self.rx_deadline = (steps != 0xFF_FFFF).then_some(end);
                }
            }
            (L11, 0x020A) | (L20, 0x020D) => {
                if self.start(Mode::Tx) {
                    self.send(self.busy_until);
                }
            }
            (L11, 0x0218) => self.cad(false),
            (L20, 0x0228) => self.cad(self.conf.get(&0x0227).is_some_and(|a| a[2] == 0x10)),
            (L20, 0x0104) => self.conf.entry(PRAM).or_default().clear(),
            (L20, 0x012D) => {
                self.conf.entry(PRAM).and_modify(|v| v.push(1));
            }
            (L20, 0x0106) => {
                let on = self.conf.get(&PRAM).is_some_and(|v| !v.is_empty());
                let magic = if on { 0x600D_B002u32 } else { 0 };
                read(&magic.to_be_bytes());
            }
            (L11, 0x010C) => {}
            // No front-end calibration without the oscillator.
            (L20, 0x0123) if !self.oscillator() => {
                self.errors |= self.xosc_error();
                self.cmd_status = 0;
            }
            (L20, 0x0112 | 0x0113) => {
                let key = u32::from(op) << 8 | u32::from(a[0]);
                self.conf.insert(key, a.to_vec());
            }
            _ => {
                if op == 0x0111 || op == 0x0123 {
                    self.busy_until = us() + 3_500 * self.slow;
                }
                self.conf.insert(op.into(), a.to_vec());
            }
        }
        if self.pending.is_some() {
            self.cmd_status = 3;
        }
        out
    }
}

fn be(b: &[u8]) -> u32 {
    b.iter().fold(0, |n, b| n << 8 | u32::from(*b))
}

// ------------------------------------------------------------------------------------------ faults

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    /// The chip resets by itself, right before the transaction, which its boot then swallows.
    Dip,
    /// As above right after the transaction: the driver waits for BUSY and goes on.
    DipAfter,
    /// It loses its power for so many ms; MISO and BUSY are then at these levels.
    Off(u64, u8, bool),
    /// MISO sticks at a byte for so many ms; the chip hears the commands, or not.
    Stuck(u64, u8, bool),
    /// BUSY stays high until NRESET.
    Hang,
    /// This transaction's answer is all zeros, all ones, or has one bit flipped.
    Zeros,
    Ones,
    Flip(u8),
    /// The MCU's bus reports an error, before the chip got the bytes or after.
    BusError(bool),
}

impl Fault {
    /// One bad transaction: nothing a healthy radio is restarted for.
    fn harmless(self) -> bool {
        matches!(
            self,
            Fault::Zeros | Fault::Ones | Fault::Flip(_) | Fault::BusError(_)
        )
    }
}

struct Bus {
    core: Core,
    n: u32,
    plan: Vec<(u32, Fault)>,
    stuck: Option<(u64, u8, bool)>,
    hung: bool,
    dio: Option<bool>,
    ms: u64,
    in_ms: u32,
    most_in_ms: u32,
    trace: Option<Vec<String>>,
}

type Shared = Rc<RefCell<Bus>>;

impl Bus {
    /// Applies a fault that lasts; those of one transaction come back.
    fn inject(&mut self, f: Fault) -> Option<Fault> {
        match f {
            Fault::Dip => self.core.power_on(),
            Fault::Off(ms, miso, busy) => self.core.cut_power(ms, miso, busy),
            Fault::Stuck(ms, byte, deaf) => self.stuck = Some((us() + ms * 1000, byte, deaf)),
            Fault::Hang => self.hung = true,
            f => return Some(f),
        }
        None
    }

    fn transfer(&mut self, w: &[u8]) -> Result<Vec<u8>, BusError> {
        let ms = us() / 1000;
        if self.ms != ms {
            (self.ms, self.in_ms) = (ms, 0);
        }
        self.in_ms += 1;
        self.most_in_ms = self.most_in_ms.max(self.in_ms);
        assert!(self.in_ms < SPIN, "the service spins at {w:02x?}");
        self.n += 1;
        let mut once = None;
        while let Some(i) = self.plan.iter().position(|p| p.0 == self.n) {
            let f = self.plan.remove(i).1;
            if let Some(t) = &mut self.trace {
                t.push(format!("--- {f:?} at transaction {}", self.n));
            }
            once = self.inject(f).or(once);
        }
        self.core.tick();
        if self.stuck.is_some_and(|s| us() >= s.0) {
            self.stuck = None;
        }
        if once == Some(Fault::BusError(false)) {
            return Err(BusError);
        }
        let mut miso = match self.stuck {
            Some((_, byte, deaf)) => {
                if !deaf {
                    self.core.window(w);
                }
                vec![byte; w.len()]
            }
            None => self.core.window(w),
        };
        match once {
            Some(Fault::Zeros) => miso.fill(0),
            Some(Fault::Ones) => miso.fill(0xFF),
            Some(Fault::Flip(bit)) => {
                let i = usize::from(bit / 8) % miso.len();
                let last = miso.len() - 1 - i;
                miso[last] ^= 1 << (bit % 8);
            }
            Some(Fault::BusError(_)) => return Err(BusError),
            Some(Fault::DipAfter) => self.core.power_on(),
            _ => {}
        }
        if let Some(t) = &mut self.trace {
            let (w, m) = (&w[..w.len().min(12)], &miso[..w.len().min(12)]);
            t.push(format!(
                "{:>9} #{} {w:02x?} -> {m:02x?} {:?}",
                us(),
                self.n,
                self.core.mode
            ));
        }
        Ok(miso)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BusError;
impl spi::Error for BusError {
    fn kind(&self) -> spi::ErrorKind {
        spi::ErrorKind::Other
    }
}

struct Spi(Shared);
impl spi::ErrorType for Spi {
    type Error = BusError;
}
impl SpiDevice for Spi {
    async fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), BusError> {
        let mut w = Vec::new();
        for op in ops.iter() {
            match op {
                Operation::Write(b) => w.extend_from_slice(b),
                Operation::Read(b) => w.resize(w.len() + b.len(), 0),
                Operation::TransferInPlace(b) => w.extend_from_slice(b),
                Operation::DelayNs(_) => {}
                Operation::Transfer(..) => panic!("unexpected SPI operation"),
            }
        }
        let mut bus = self.0.borrow_mut();
        if w.is_empty() {
            bus.core.wake();
            return Ok(());
        }
        let miso = bus.transfer(&w)?;
        let mut at = 0;
        for op in ops.iter_mut() {
            match op {
                Operation::Write(b) => at += b.len(),
                Operation::Read(b) | Operation::TransferInPlace(b) => {
                    b.copy_from_slice(&miso[at..at + b.len()]);
                    at += b.len();
                }
                _ => {}
            }
        }
        Ok(())
    }
}

struct BusyPin(Shared);
struct IrqPin(Shared);
struct ResetPin(Shared);
struct Delay;
impl ErrorType for BusyPin {
    type Error = core::convert::Infallible;
}
impl ErrorType for IrqPin {
    type Error = core::convert::Infallible;
}
impl ErrorType for ResetPin {
    type Error = core::convert::Infallible;
}
impl BusyPin {
    fn high(&self) -> bool {
        let mut b = self.0.borrow_mut();
        b.core.busy() || b.hung
    }
}
impl InputPin for BusyPin {
    fn is_high(&mut self) -> Pin<bool> {
        Ok(self.high())
    }
    fn is_low(&mut self) -> Pin<bool> {
        Ok(!self.high())
    }
}
async fn when(mut f: impl FnMut() -> bool) -> Pin {
    core::future::poll_fn(|_| {
        if f() {
            core::task::Poll::Ready(Ok(()))
        } else {
            core::task::Poll::Pending
        }
    })
    .await
}
macro_rules! no_edges {
    () => {
        async fn wait_for_rising_edge(&mut self) -> Pin {
            core::future::pending().await
        }
        async fn wait_for_falling_edge(&mut self) -> Pin {
            core::future::pending().await
        }
        async fn wait_for_any_edge(&mut self) -> Pin {
            core::future::pending().await
        }
    };
}
impl Wait for BusyPin {
    async fn wait_for_high(&mut self) -> Pin {
        when(|| self.high()).await
    }
    async fn wait_for_low(&mut self) -> Pin {
        when(|| {
            self.0.borrow_mut().core.working = false;
            !self.high()
        })
        .await
    }
    no_edges!();
}
impl Wait for IrqPin {
    async fn wait_for_high(&mut self) -> Pin {
        when(|| {
            let mut b = self.0.borrow_mut();
            let level = b.core.dio();
            b.dio.unwrap_or(level)
        })
        .await
    }
    async fn wait_for_low(&mut self) -> Pin {
        core::future::pending().await
    }
    no_edges!();
}
impl OutputPin for ResetPin {
    fn set_low(&mut self) -> Pin {
        let mut b = self.0.borrow_mut();
        b.hung = false;
        b.core.nreset(false);
        Ok(())
    }
    fn set_high(&mut self) -> Pin {
        self.0.borrow_mut().core.nreset(true);
        Ok(())
    }
}
impl DelayNs for Delay {
    async fn delay_ns(&mut self, ns: u32) {
        Timer::after(Duration::from_nanos(ns.into())).await;
    }
}

struct NoWake;
impl RadioWake for NoWake {
    fn wake(&self, _: RadioEvent) {}
}

// -------------------------------------------------------------------------------------------- rig

fn hw(kind: Kind, tcxo: bool) -> LoraHwCaps {
    LoraHwCaps {
        chip: match kind {
            SX => LoraChipKind::Sx1262,
            L11 => LoraChipKind::Lr1110,
            L20 => LoraChipKind::Lr2021,
        },
        tcxo: tcxo.then_some(Tcxo {
            mv: 1800,
            startup_us: 5000,
        }),
        dio2_rf_switch: kind == SX,
        rx_tx_enable_pins: false,
        max_power_dbm: 22,
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    }
}

fn modem(sf: u8) -> ModemConfig {
    ModemConfig {
        freq_hz: 869_618_000,
        bw_hz: 62_500,
        sf,
        cr: 5,
        tx_power_dbm: 22,
        sync_word: 0x12,
        preamble_len: 32,
    }
}

thread_local! {
    /// Every so many transactions of a [`sweep`], unless `QA_STRIDE` says otherwise.
    static STRIDE: Cell<u32> = const { Cell::new(1) };
    /// `probe.interval`: 0 for a node without calibration CADs, which can find a dead chip too.
    static PROBES: Cell<u8> = const { Cell::new(15) };
    /// What GetRssiInst answers outside RX, which no datasheet says: 0 dBm or the lowest value.
    static IDLE_RSSI: Cell<u8> = const { Cell::new(0) };
    /// Whether the node has run long enough before the fault to know its noise floor.
    static SETTLED: Cell<bool> = const { Cell::new(false) };
    /// Whether [`changed`] is a fast modem, whose frames are shorter than a channel check's time limit.
    static FAST: Cell<bool> = const { Cell::new(false) };
    /// GetStatus as a command does not clear the cause of the last reset.
    static CAUSE_STICKS: Cell<bool> = const { Cell::new(false) };
    /// The supply breaks down at every start of a transmission.
    static WEAK: Cell<bool> = const { Cell::new(false) };
}

/// Settings unlike those of the start in every field.
fn changed() -> ModemConfig {
    let fast = FAST.get();
    ModemConfig {
        freq_hz: 868_100_000,
        bw_hz: if fast { 250_000 } else { 125_000 },
        sf: if fast { 7 } else { 9 },
        cr: 7,
        tx_power_dbm: 13,
        sync_word: 0x34,
        preamble_len: 24,
    }
}

fn payload(id: u16) -> Vec<u8> {
    let [a, b] = id.to_be_bytes();
    vec![a, b, 0xA5, 1, 2, 3, 4, 5, 6, 7, 8, 9]
}

static CLOCK: Mutex<()> = Mutex::new(());
fn clock() -> MutexGuard<'static, ()> {
    CLOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A frame to send.
struct Out {
    data: Vec<u8>,
    lbt: bool,
    /// When a channel check refused it first, ms.
    refused: Option<u64>,
}

/// `cad.ceiling`: a frame refused for so long goes out without a channel check.
const CEILING_MS: u64 = 15_000;

/// The mesh task: sends its queue as the dispatcher does (a refused frame goes back to the front and
/// is forced after the ceiling, a failed one is dropped), drains, maintains, and recovers a receiver
/// that is off for 8 s.
struct Node {
    bus: Shared,
    port: RadioPort,
    ctl: RadioControl,
    queue: VecDeque<Out>,
    flying: Option<Out>,
    hold: u64,
    deaf_since: Option<u64>,
    next: u16,
    sent: Vec<Vec<u8>>,
    failed: Vec<Vec<u8>>,
    got: Vec<Vec<u8>>,
    /// What was asked for, and when.
    asked: Vec<(u64, ModemConfig)>,
    gain: bool,
    dc: bool,
}

impl Node {
    async fn run(&mut self, ms: u64, step: u64) {
        let mut buf = [0u8; MAX_TRANS_UNIT];
        for _ in 0..ms.div_ceil(step) {
            MockDriver::get().advance(Duration::from_millis(step));
            for _ in 0..3 {
                yield_now().await;
            }
            let now = us() / 1000;
            while let Some(m) = self.port.recv_raw(&mut buf) {
                self.got.push(buf[..usize::from(m.len)].to_vec());
            }
            if let Some(out) = self.port.take_send_outcome() {
                let mut f = self.flying.take().expect("an outcome without a frame");
                match out {
                    TxOutcome::Sent { .. } => self.sent.push(f.data),
                    TxOutcome::Failed => self.failed.push(f.data),
                    TxOutcome::LbtRefused | TxOutcome::Gated => {
                        if out == TxOutcome::LbtRefused {
                            f.refused.get_or_insert(now);
                        }
                        self.queue.push_front(f);
                        self.hold = now + 120;
                    }
                }
            }
            if self.flying.is_none()
                && now >= self.hold
                && let Some(f) = self.queue.front()
            {
                let forced = f.refused.is_some_and(|t| now - t >= CEILING_MS);
                let r = if f.lbt && !forced {
                    self.port.start_send_raw(&f.data)
                } else {
                    self.port.start_send_raw_no_lbt(&f.data)
                };
                if r.is_ok() {
                    self.flying = self.queue.pop_front();
                }
            }
            if self.port.ms_until_maintenance(now as u32) == Some(0) {
                self.port.maintenance(now as u32);
            }
            if self.port.is_in_recv_mode() || self.port.is_tx_active() {
                self.deaf_since = None;
            } else if now - *self.deaf_since.get_or_insert(now) > 8_000 {
                self.deaf_since = Some(now);
                self.port.recover_rx_state();
            }
        }
    }

    fn send(&mut self, lbt: bool) -> Vec<u8> {
        self.next += 1;
        let p = payload(self.next);
        self.queue.push_back(Out {
            data: p.clone(),
            lbt,
            refused: None,
        });
        p
    }

    fn hear(&mut self, preamble: u64, body: u64) -> Vec<u8> {
        self.next += 1;
        self.bus
            .borrow_mut()
            .core
            .incoming(self.next, preamble, body);
        payload(self.next | 0x8000)
    }

    fn set(&mut self, cfg: ModemConfig) {
        self.asked.push((us(), cfg));
        self.ctl.set_modem_config(cfg);
    }

    fn set_gain(&mut self, on: bool) {
        self.gain = on;
        self.ctl.set_rx_boosted_gain(on);
    }

    fn set_dc(&mut self, on: bool) {
        self.dc = on;
        self.ctl.set_rx_duty_cycle(on);
        // The role asks for the re-entry as `set_rx_duty_cycle` documents.
    }

    fn cfg(&self) -> ModemConfig {
        self.asked.last().unwrap().1
    }

    /// The chip receives with exactly these settings, whatever the driver believes.
    fn receives(&self, want: &Conf) -> bool {
        let mut b = self.bus.borrow_mut();
        b.core.tick();
        !b.hung
            && b.stuck.is_none()
            && b.core.off.is_none()
            && !b.core.held
            && b.core.mode == Mode::Rx
            && b.core.dc.is_some() == self.ctl.rx_duty_cycle_active()
            && b.core.rx_view() == *want
    }
}

fn drive<C: LoRaChip, T>(
    chip: C,
    h: LoraHwCaps,
    bus: Shared,
    f: impl AsyncFnOnce(&mut Node) -> T,
) -> T {
    let shared = Box::leak(Box::new(RadioShared::new(
        &NoWake,
        Box::leak(Box::default()),
    )));
    let (service, port) = radio_split(chip, h, modem(8), shared);
    let ctl = port.control();
    ctl.set_tx_open(true);
    ctl.set_cad_config(CadConfig {
        auto: false,
        offset: 0,
        probe_interval_s: PROBES.get(),
        busycap_pct: 0,
        stored_base: 0,
    });
    let mut node = Node {
        bus,
        port,
        ctl,
        queue: VecDeque::new(),
        flying: None,
        hold: 0,
        deaf_since: None,
        next: 0,
        sent: Vec::new(),
        failed: Vec::new(),
        got: Vec::new(),
        asked: Vec::new(),
        gain: true,
        dc: false,
    };
    node.set(modem(8));
    block_on(async move {
        match select(service.run(), f(&mut node)).await {
            Either::First(never) => match never {},
            Either::Second(out) => out,
        }
    })
}

/// A node with this chip, from power-on.
fn with_node<T>(kind: Kind, tcxo: bool, slow: u64, f: impl AsyncFnOnce(&mut Node) -> T) -> T {
    MockDriver::get().reset();
    let mut core = Core::new(kind, tcxo);
    core.slow = slow;
    let bus = Rc::new(RefCell::new(Bus {
        core,
        n: 0,
        plan: Vec::new(),
        stuck: None,
        hung: false,
        dio: None,
        ms: 0,
        in_ms: 0,
        most_in_ms: 0,
        trace: std::env::var("QA_TRACE").is_ok().then(Vec::new),
    }));
    let (spi, busy) = (Spi(bus.clone()), BusyPin(bus.clone()));
    let (irq, reset) = (IrqPin(bus.clone()), ResetPin(bus.clone()));
    let h = hw(kind, tcxo);
    match kind {
        SX => {
            let pins = Sx126xPins {
                busy,
                dio1: irq,
                reset,
                rx_en: None::<NoPin>,
                tx_en: None::<NoPin>,
                lna_bypass: None,
            };
            drive(
                Sx126x::new(spi, pins, Delay, LoraChipKind::Sx1262),
                h,
                bus,
                f,
            )
        }
        L11 => {
            let board = Lr1110Config {
                rf_switch: em_radio::lr1110::RfSwitchConfig {
                    enable: 0x03,
                    rx: 0x01,
                    tx: 0x03,
                    tx_hp: 0x02,
                    ..Default::default()
                },
                rx_boosted: true,
                pa_duty_cycle: 4,
                pa_hp_sel: 7,
            };
            drive(
                Lr1110::new(spi, Lr1110Pins { busy, irq, reset }, Delay, board),
                h,
                bus,
                f,
            )
        }
        L20 => {
            let board = Lr2021Config {
                irq_dio: 8,
                rx_boosted: true,
                ..Default::default()
            };
            drive(
                Lr2021::new(spi, Lr2021Pins { busy, irq, reset }, Delay, board),
                h,
                bus,
                f,
            )
        }
    }
}

type Key = (Kind, bool, [u32; 7], bool, bool);

thread_local! {
    static GOLDEN: RefCell<HashMap<Key, (Conf, Conf)>> = RefCell::default();
}

/// The settings of a transmission and of reception on a chip that nothing ever happened to.
fn golden(kind: Kind, tcxo: bool, cfg: ModemConfig, gain: bool, dc: bool) -> (Conf, Conf) {
    let c = &cfg;
    let nums = [
        c.freq_hz,
        c.bw_hz,
        c.sf.into(),
        c.cr.into(),
        c.tx_power_dbm as u32,
        c.sync_word.into(),
        c.preamble_len.into(),
    ];
    let key = (kind, tcxo, nums, gain, dc);
    if let Some(g) = GOLDEN.with_borrow(|g| g.get(&key).cloned()) {
        return g;
    }
    let g = with_node(kind, tcxo, 1, async |n: &mut Node| {
        n.run(1_000, 1).await;
        n.set_dc(dc);
        n.set_gain(gain);
        n.set(cfg);
        n.run(1_000, 1).await;
        n.send(true);
        n.run(6_000, 1).await;
        assert_eq!(n.sent.len(), 1, "a sound chip does not send: {key:?}");
        assert_eq!(n.ctl.restarts().0, 0);
        let b = n.bus.borrow();
        let air = b.core.air.iter().find(|a| a.whole).expect("nothing on air");
        assert_eq!(b.core.mode, Mode::Rx);
        (air.conf.clone(), b.core.rx_view())
    });
    GOLDEN.with_borrow_mut(|m| m.insert(key, g.clone()));
    g
}

/// What differs between two sets of settings.
fn diff(got: &Conf, want: &Conf) -> String {
    let mut s = String::new();
    for k in got
        .keys()
        .chain(want.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        let (g, w) = (got.get(k), want.get(k));
        if g != w {
            s += &format!("{k:#x}: {g:02x?} not {w:02x?}; ");
        }
    }
    s
}

/// A frame sent while the chip had other settings, twice on air, or reported falsely.
fn judge_air(kind: Kind, tcxo: bool, n: &Seen) -> Vec<String> {
    let mut bad = Vec::new();
    for a in &n.air {
        // Settings asked for since the frame was handed over may be too late for it.
        let ok = n.asked.iter().enumerate().any(|(i, (_, c))| {
            let over = n
                .asked
                .get(i + 1)
                .is_some_and(|next| a.start > next.0 + 700_000);
            let g = golden(kind, tcxo, *c, true, false).0;
            !over && a.start >= n.asked[i].0 && g == a.conf
        });
        if !ok && a.whole {
            let (_, c) = n.asked.iter().rfind(|(t, _)| *t <= a.start).unwrap();
            let d = diff(&a.conf, &golden(kind, tcxo, *c, true, false).0);
            bad.push(format!("WRONG SETTINGS on air at {} us: {d}", a.start));
        }
    }
    let on_air = |p: &Vec<u8>| n.air.iter().filter(|a| a.whole && a.payload == *p).count();
    for p in &n.sent {
        if on_air(p) == 0 {
            bad.push(format!("REPORTED SENT but not on air: {:02x?}", &p[..2]));
        }
    }
    let mut ids: Vec<_> = n.air.iter().map(|a| a.payload.clone()).collect();
    ids.sort();
    ids.dedup();
    for p in &ids {
        if on_air(p) > 1 {
            bad.push(format!(
                "SENT TWICE: {:02x?}, {} times",
                &p[..2.min(p.len())],
                on_air(p)
            ));
        }
    }
    bad
}

/// What a run left, to be judged once the clock is free for the golden runs.
#[derive(Default)]
struct Seen {
    air: Vec<Air>,
    asked: Vec<(u64, ModemConfig)>,
    sent: Vec<Vec<u8>>,
    restarts: u32,
    reason: String,
    /// NRESET pulses after the first bring-up.
    pulses: u32,
    /// Transactions of the window under attack.
    steps: u32,
    bad: Vec<String>,
}

impl Seen {
    fn of(n: &Node, pulses_before: u32, steps: u32, bad: Vec<String>) -> Self {
        let b = n.bus.borrow();
        let (restarts, reason) = n.ctl.restarts();
        if let Some(t) = &b.trace {
            println!("{}", t.join("\n"));
        }
        Seen {
            air: b.core.air.clone(),
            asked: n.asked.clone(),
            sent: n.sent.clone(),
            restarts,
            reason: reason.label().into(),
            pulses: b.core.pulses - pulses_before,
            steps,
            bad,
        }
    }
}

// -------------------------------------------------------------------------------------- scenarios

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scene {
    /// Nothing but floor samples and CAD probes, with a frame right in one of them.
    Idle,
    Send,
    SendNoLbt,
    SendBusy,
    Receive,
    Settings,
    Gain,
    AgcReset,
    Recalibrate,
    DutyToggle,
    Recover,
    /// A reset by itself, whose repair is then disturbed.
    Repair,
    Boot,
}

const SCENES: [Scene; 13] = [
    Scene::Idle,
    Scene::Send,
    Scene::SendNoLbt,
    Scene::SendBusy,
    Scene::Receive,
    Scene::Settings,
    Scene::Gain,
    Scene::AgcReset,
    Scene::Recalibrate,
    Scene::DutyToggle,
    Scene::Recover,
    Scene::Repair,
    Scene::Boot,
];

async fn act(n: &mut Node, scene: Scene) {
    match scene {
        Scene::Idle => {
            n.run(13_000, 20).await;
            // A sample is due within the next seconds.
            n.run(4_000, 1).await;
        }
        Scene::Send => {
            n.send(true);
            n.run(900, 1).await;
        }
        Scene::SendNoLbt => {
            n.send(false);
            n.run(900, 1).await;
        }
        Scene::SendBusy => {
            n.bus.borrow_mut().core.channel_busy = true;
            n.send(true);
            n.run(100, 1).await;
            n.bus.borrow_mut().core.channel_busy = false;
            n.run(900, 1).await;
        }
        Scene::Receive => {
            n.hear(130, 200);
            n.run(500, 1).await;
        }
        Scene::Settings => {
            n.set(ModemConfig {
                sf: 8,
                tx_power_dbm: 17,
                ..changed()
            });
            n.run(800, 1).await;
        }
        Scene::Gain => {
            n.set_gain(!n.gain);
            n.run(200, 1).await;
        }
        Scene::AgcReset => {
            n.ctl.reset_agc();
            n.run(300, 1).await;
        }
        Scene::Recalibrate => {
            n.ctl.recalibrate();
            n.run(300, 1).await;
        }
        Scene::DutyToggle => {
            n.set_dc(!n.dc);
            n.run(400, 1).await;
        }
        Scene::Recover => {
            n.port.recover_rx_state();
            n.run(400, 1).await;
        }
        Scene::Repair => {
            n.send(true);
            n.run(2_000, 1).await;
        }
        Scene::Boot => n.run(1_500, 1).await,
    }
}

/// Limit for a node to work again after the fault is over, at the default sample interval: 40 s until
/// it is found, as documented, twice for a fault during the repair, and some pauses. The documented
/// time itself has its own tests.
const BOUND_MS: u64 = 90_000;

/// Runs a scene with a fault right before its transaction `at`, then proves the node.
fn attack(kind: Kind, tcxo: bool, dc: bool, scene: Scene, at: Option<(u32, Fault)>) -> Seen {
    // Every setting differs from the start, except in the runs that begin with it.
    let boot = scene == Scene::Boot;
    let want = match scene {
        Scene::Settings => ModemConfig {
            sf: 8,
            tx_power_dbm: 17,
            ..changed()
        },
        Scene::Boot => modem(8),
        _ => changed(),
    };
    let gain = boot || scene == Scene::Gain;
    let end_dc = dc != (scene == Scene::DutyToggle);
    let rx = golden(kind, tcxo, want, gain, end_dc).1;
    let mut seen = with_node(kind, tcxo, 1, async |n: &mut Node| {
        let mut bad = Vec::new();
        n.set_dc(dc);
        if !boot {
            n.run(600, 1).await;
            n.set_gain(false);
            n.set(changed());
            n.run(1_400, 1).await;
        }
        if SETTLED.get() {
            n.run(32_000, 20).await;
        }
        let base = n.bus.borrow().n;
        let pulses = match kind {
            // The LR2021's `init` resets the chip once more.
            L20 if boot => 2,
            _ if boot => 1,
            _ => n.bus.borrow().core.pulses,
        };
        if scene == Scene::Repair {
            n.bus.borrow_mut().inject(Fault::Dip);
        }
        if let Some((at, f)) = at {
            n.bus.borrow_mut().plan.push((base + 1 + at, f));
        }
        act(n, scene).await;
        let steps = n.bus.borrow().n - base;
        if at.is_none() {
            return Seen::of(n, pulses, steps, bad);
        }
        let harmless = at.is_some_and(|(_, f)| f.harmless()) && scene != Scene::Repair;
        let mut left = BOUND_MS;
        if harmless {
            n.run(3_000, 5).await;
        }
        while !n.receives(&rx) && left > 0 {
            n.run(100, 20).await;
            left -= 100;
        }
        // It may take one more sample until it is found out: a chip that only seems to work.
        if left == 0 {
            let got = n.bus.borrow().core.rx_view();
            let b = n.bus.borrow();
            bad.push(format!(
                "NOT REPAIRED after {} s: {:?}, in_recv {}, in force {}, {}",
                BOUND_MS / 1000,
                b.core.mode,
                n.port.is_in_recv_mode(),
                n.ctl.in_force(),
                diff(&got, &rx)
            ));
        }
        // The proof: one frame out, one in.
        n.run(400, 1).await;
        let out = n.send(true);
        n.run(1_500, 1).await;
        let heard = n.hear(130, 200);
        n.run(500, 1).await;
        if left > 0 {
            if !n.sent.contains(&out) {
                bad.push("PROOF: a frame does not go out".into());
            }
            if !n.got.contains(&heard) {
                bad.push("PROOF: a frame is not received".into());
            }
            if n.ctl.running_config() != Some(want) {
                bad.push(format!("PROOF: shows {:?}", n.ctl.running_config()));
            }
        }
        let seen = Seen::of(n, pulses, steps, bad);
        n.bus.borrow_mut().trace = None;
        seen
    });
    let more = judge_air(kind, tcxo, &seen);
    seen.bad.extend(more);
    // A bring-up that fails at boot is repeated, some of it within `probe`: that harms nothing.
    let judged = !matches!(scene, Scene::Repair | Scene::Boot);
    if judged && at.is_some_and(|(_, f)| f.harmless()) && seen.pulses > 0 {
        let what = format!("RESTARTED for one bad transaction ({})", seen.reason);
        seen.bad.push(what);
    }
    if !boot && at.is_some() && (seen.restarts > 0) != (seen.pulses > 0) {
        seen.bad.push(format!(
            "COUNT shows {} restarts after {} pulses of NRESET",
            seen.restarts, seen.pulses
        ));
    }
    seen
}

/// Every transaction of every scene, with each of the faults. Returns what broke, by kind of failure.
fn sweep(
    kind: Kind,
    tcxo: bool,
    scenes: &[Scene],
    faults: &[Fault],
) -> BTreeMap<String, Vec<String>> {
    let stride: u32 = std::env::var("QA_STRIDE").map_or(STRIDE.get(), |s| s.parse().unwrap());
    let mut broken: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut runs = 0;
    for &scene in scenes {
        for dc in [false, true] {
            if dc && kind != SX
                || kind != SX && matches!(scene, Scene::AgcReset | Scene::DutyToggle)
            {
                continue;
            }
            if kind == SX && scene == Scene::Recalibrate {
                continue;
            }
            let steps = attack(kind, tcxo, dc, scene, None).steps;
            assert!(steps > 0, "{scene:?} does nothing");
            for &f in faults {
                for at in (0..steps).step_by(stride as usize) {
                    runs += 1;
                    let run = std::panic::AssertUnwindSafe(|| {
                        attack(kind, tcxo, dc, scene, Some((at, f)))
                    });
                    let bad = match std::panic::catch_unwind(run) {
                        Ok(s) => s.bad,
                        Err(e) => vec![format!(
                            "PANIC: {}",
                            e.downcast_ref::<String>().cloned().unwrap_or_default()
                        )],
                    };
                    for b in bad {
                        let class: String = b.split([':', '(']).next().unwrap().into();
                        let class = class
                            .split(" at ")
                            .next()
                            .unwrap()
                            .split(" after ")
                            .next()
                            .unwrap()
                            .to_string();
                        broken
                            .entry(format!("{class} | {scene:?}, dc {dc}, {f:?}"))
                            .or_default()
                            .push(format!("at {at} of {steps}: {b}"));
                    }
                }
            }
        }
    }
    let all = broken.len();
    broken.retain(|class, _| !known_limit(kind, class));
    let left_out = all - broken.len();
    println!("{kind:?}, TCXO {tcxo}: {runs} runs, {left_out} known limits left out");
    broken
}

/// Whether this kind of failure only shows a known limit of the driver (see the top of this file).
fn known_limit(kind: Kind, class: &str) -> bool {
    let is = |s: &str| class.starts_with(s);
    let in_scene = |s: &str| class.contains(&format!("| {s},"));
    let wrong = is("WRONG");
    // After SetCad, whose start behind a clear channel goes on to the end of the frame.
    (wrong || is("SENT TWICE")) && class.ends_with("Hang")
        // Between the last check and SetTx.
        || wrong && class.ends_with("DipAfter")
        || is("RESTARTED")
            && class.contains("BusError")
            && (in_scene("AgcReset") || in_scene("Recalibrate"))
        || kind == L20
            && (wrong || is("NOT REPAIRED"))
            && (class.contains("Stuck") || class.ends_with("DipAfter"))
            && (in_scene("Boot") || in_scene("Repair"))
}

/// The failures of these kinds only.
fn only(
    mut broken: BTreeMap<String, Vec<String>>,
    kinds: &[&str],
) -> BTreeMap<String, Vec<String>> {
    broken.retain(|class, _| kinds.iter().any(|k| class.starts_with(k)));
    broken
}

/// What one bad transaction must never do. That it can leave a register wrong is another test's.
const NEVER: [&str; 5] = ["RESTARTED", "COUNT", "SENT TWICE", "REPORTED", "PANIC"];

fn report(broken: BTreeMap<String, Vec<String>>) {
    for (class, cases) in &broken {
        println!("{:>4} x {class}\n       {}", cases.len(), cases[0]);
    }
    assert!(broken.is_empty(), "{} kinds of failure", broken.len());
}

// ------------------------------------------------------------------------- one fault, everywhere

const LOSSES: [Fault; 5] = [
    Fault::Dip,
    Fault::DipAfter,
    Fault::Off(300, 0x00, false),
    Fault::Off(2_500, 0xFF, true),
    Fault::Hang,
];
const STICKS: [Fault; 4] = [
    Fault::Stuck(150, 0x00, false),
    Fault::Stuck(4_000, 0xFF, false),
    Fault::Stuck(150, 0xFF, true),
    Fault::Stuck(4_000, 0x00, true),
];
const GLITCHES: [Fault; 7] = [
    Fault::Zeros,
    Fault::Ones,
    Fault::Flip(0),
    Fault::Flip(3),
    Fault::Flip(9),
    Fault::BusError(false),
    Fault::BusError(true),
];

/// The simulated chips themselves: a sound one passes every scene and is never reset.
#[test]
fn a_sound_chip_passes_every_scene() {
    let _c = clock();
    for kind in [SX, L11, L20] {
        for tcxo in [true, false] {
            for scene in SCENES {
                for dc in [false, true] {
                    // An LR chip with a crystal that was reset is the matter of its own test.
                    if kind != SX && (dc || !tcxo && scene == Scene::Repair) {
                        continue;
                    }
                    // A fault that never comes.
                    let s = attack(kind, tcxo, dc, scene, Some((u32::MAX / 2, Fault::Zeros)));
                    assert_eq!(s.bad, [""; 0], "{kind:?} {tcxo} {scene:?} {dc}");
                    let one = u32::from(scene == Scene::Repair);
                    assert_eq!(s.restarts, one, "{kind:?} {scene:?} {dc}");
                    assert_eq!(s.pulses > 0, one > 0, "{kind:?} {scene:?} {dc}");
                }
            }
        }
    }
}

#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn sx1262_lost_at_any_transaction_is_repaired() {
    let _c = clock();
    report(sweep(SX, true, &SCENES, &LOSSES));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn sx1262_with_a_crystal_lost_at_any_transaction_sends_nothing_wrong() {
    let _c = clock();
    report(sweep(SX, false, &SCENES, &[Fault::Dip, Fault::DipAfter]));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn sx1262_bus_stuck_from_any_transaction_is_repaired() {
    let _c = clock();
    report(sweep(SX, true, &SCENES, &STICKS));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn sx1262_one_bad_transaction_restarts_nothing() {
    let _c = clock();
    report(only(sweep(SX, true, &SCENES, &GLITCHES), &NEVER));
}

#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr1110_lost_at_any_transaction_is_repaired() {
    let _c = clock();
    report(sweep(L11, true, &SCENES, &LOSSES));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr1110_with_a_crystal_lost_at_any_transaction_sends_nothing_wrong() {
    let _c = clock();
    report(sweep(L11, false, &SCENES, &[Fault::Dip, Fault::DipAfter]));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr1110_bus_stuck_from_any_transaction_is_repaired() {
    let _c = clock();
    report(sweep(L11, true, &SCENES, &STICKS));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr1110_one_bad_transaction_restarts_nothing() {
    let _c = clock();
    report(only(sweep(L11, true, &SCENES, &GLITCHES), &NEVER));
}

#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr2021_lost_at_any_transaction_is_repaired() {
    let _c = clock();
    report(sweep(L20, true, &SCENES, &LOSSES));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr2021_with_a_crystal_lost_at_any_transaction_sends_nothing_wrong() {
    let _c = clock();
    report(sweep(L20, false, &SCENES, &[Fault::Dip, Fault::DipAfter]));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr2021_bus_stuck_from_any_transaction_is_repaired() {
    let _c = clock();
    report(sweep(L20, true, &SCENES, &STICKS));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr2021_one_bad_transaction_restarts_nothing() {
    let _c = clock();
    report(only(sweep(L20, true, &SCENES, &GLITCHES), &NEVER));
}

/// The bus is dead for a few milliseconds: some commands never reach a chip that is otherwise sound.
fn dropout(kind: Kind) {
    let _c = clock();
    let short = [1, 2, 5, 20].map(|ms| Fault::Stuck(ms, 0xFF, true));
    report(sweep(kind, true, &SCENES, &short));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn sx1262_a_short_bus_dropout_leaves_no_wrong_setting() {
    dropout(SX);
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr1110_a_short_bus_dropout_leaves_no_wrong_setting() {
    dropout(L11);
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr2021_a_short_bus_dropout_leaves_no_wrong_setting() {
    dropout(L20);
}

/// With `probe.interval` 0 and nothing to send, the checks alone have to find it.
fn without_probes(kind: Kind, stride: u32) {
    let _c = clock();
    PROBES.set(0);
    STRIDE.set(stride);
    let quiet = [
        Scene::Idle,
        Scene::Receive,
        Scene::Settings,
        Scene::Gain,
        Scene::AgcReset,
        Scene::Recalibrate,
        Scene::Recover,
    ];
    let broken = sweep(kind, true, &quiet, &[Fault::Dip, Fault::Off(300, 0, false)]);
    PROBES.set(15);
    STRIDE.set(1);
    report(only(broken, &["NOT REPAIRED", "PANIC"]));
}
#[test]
fn sx1262_without_probes_a_reset_is_found() {
    without_probes(SX, 11);
}
#[test]
fn lr1110_without_probes_a_reset_is_found() {
    without_probes(L11, 11);
}
#[test]
fn lr2021_without_probes_a_reset_is_found() {
    without_probes(L20, 11);
}
#[test]
#[ignore = "half a minute: a fault at every transaction"]
fn without_probes_a_reset_at_any_transaction_is_found() {
    for kind in [SX, L11, L20] {
        without_probes(kind, 1);
    }
}

/// As the sweeps of lost chips, on a node with nothing to send, whatever the RSSI of a chip that does
/// not receive reads as: the calibration CADs are held back when it reads high.
fn quiet_node(kind: Kind) {
    let _c = clock();
    let quiet = [Scene::Idle, Scene::Receive, Scene::Recover];
    let mut all = BTreeMap::new();
    SETTLED.set(true);
    for raw in [0, 255] {
        IDLE_RSSI.set(raw);
        for (class, cases) in sweep(kind, true, &quiet, &LOSSES) {
            all.insert(format!("{class}, idle RSSI raw {raw}"), cases);
        }
    }
    IDLE_RSSI.set(0);
    SETTLED.set(false);
    report(only(all, &["NOT REPAIRED", "PANIC"]));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn sx1262_of_a_quiet_node_lost_at_any_transaction_is_repaired() {
    quiet_node(SX);
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr1110_of_a_quiet_node_lost_at_any_transaction_is_repaired() {
    quiet_node(L11);
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr2021_of_a_quiet_node_lost_at_any_transaction_is_repaired() {
    quiet_node(L20);
}

/// Frames of 40 ms: a whole one fits into the time that a failed channel check is waited for.
fn short_frames(kind: Kind) {
    let _c = clock();
    FAST.set(true);
    let faults = [GLITCHES.as_slice(), &LOSSES, &STICKS].concat();
    let scenes = [Scene::Send, Scene::SendBusy, Scene::SendNoLbt];
    let broken = sweep(kind, true, &scenes, &faults);
    FAST.set(false);
    report(only(broken, &["SENT TWICE", "REPORTED", "WRONG", "PANIC"]));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn sx1262_a_short_frame_goes_out_once() {
    short_frames(SX);
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr1110_a_short_frame_goes_out_once() {
    short_frames(L11);
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr2021_a_short_frame_goes_out_once() {
    short_frames(L20);
}

// ------------------------------------------------------------------- what the sweeps found, in short

/// One scene with these faults at each of its transactions; failures of these kinds only.
fn scene(kind: Kind, scene: Scene, faults: &[Fault], kinds: &[&str]) {
    report(only(sweep(kind, true, &[scene], faults), kinds));
}

/// A reset between RX_DONE and the RX entry behind it leaves the driver neither in RX nor in standby: a
/// chip in standby is no sound one then. The channel check that would find it too runs only when the
/// RSSI reads quiet, and here a chip in standby reads 0 dBm ([`IDLE_RSSI`]); what a real one reads is
/// not known.
#[test]
fn lr1110_reset_while_a_frame_is_read_is_found() {
    let _c = clock();
    SETTLED.set(true);
    let run = std::panic::catch_unwind(|| {
        scene(L11, Scene::Receive, &[Fault::Dip], &["NOT REPAIRED"]);
    });
    SETTLED.set(false);
    run.unwrap();
}

/// CAD_DONE behind a bad answer must not be cleared unread: the frame would go out unseen, be refused
/// to the mesh task, and be sent again.
#[test]
fn lr2021_one_bad_answer_sends_no_short_frame_twice() {
    let _c = clock();
    FAST.set(true);
    let glitches = [Fault::Zeros, Fault::Ones];
    let run = std::panic::catch_unwind(|| scene(L20, Scene::Send, &glitches, &["SENT TWICE"]));
    FAST.set(false);
    run.unwrap();
}

/// The packet parameters of the RX entry after a transmit get lost. With the length taken for set, the
/// receiver would accept no frame longer than the last one sent.
#[test]
fn sx1262_a_bus_dropout_after_a_transmit_keeps_no_wrong_receive_length() {
    let _c = clock();
    let out = [Fault::Stuck(2, 0xFF, true)];
    scene(SX, Scene::Send, &out, &["NOT REPAIRED"]);
}

/// A gain change that the chip does not hear must not be taken for done.
#[test]
fn lr_a_bus_dropout_during_a_gain_change_keeps_no_wrong_gain() {
    let _c = clock();
    let out = [Fault::Stuck(2, 0xFF, true)];
    let mut all = only(sweep(L11, true, &[Scene::Gain], &out), &["NOT REPAIRED"]);
    for (class, cases) in only(sweep(L20, true, &[Scene::Gain], &out), &["NOT REPAIRED"]) {
        all.insert(format!("{class}, LR2021"), cases);
    }
    report(all);
}

/// The wake from the sleep in a recalibration overwrites the cause of a reset just before it. With a
/// crystal such a chip starts to receive, but without what `init` set.
#[test]
fn lr_a_reset_during_a_recalibration_is_found() {
    let _c = clock();
    let dips = [Fault::Dip, Fault::DipAfter];
    PROBES.set(0);
    let mut all = sweep(L11, false, &[Scene::Recalibrate], &dips);
    for (class, cases) in sweep(L20, false, &[Scene::Recalibrate], &dips) {
        all.insert(format!("{class}, LR2021"), cases);
    }
    PROBES.set(15);
    report(all);
}

/// Semtech's sources are the only word for it that the cause clears.
#[test]
fn lr_a_cause_that_does_not_clear_restarts_nothing() {
    let _c = clock();
    CAUSE_STICKS.set(true);
    let run = std::panic::catch_unwind(|| {
        for kind in [L11, L20] {
            with_node(kind, true, 1, async |n: &mut Node| {
                n.run(3_000, 5).await;
                let sent = [n.send(true), n.send(false)];
                n.run(120_000, 10).await;
                n.ctl.recalibrate();
                n.run(120_000, 10).await;
                assert_eq!(n.ctl.restarts().0, 0, "{kind:?}");
                assert_eq!(n.sent, sent, "{kind:?}");
                assert_eq!(n.bus.borrow_mut().core.mode, Mode::Rx, "{kind:?}");
            });
        }
    });
    CAUSE_STICKS.set(false);
    run.unwrap();
}

/// The frame goes back to the queue each time and is tried again as soon as the chip works. An hour of
/// that at one restart a second would keep the node deaf for most of the time.
#[test]
fn lr2021_a_supply_too_weak_to_send_restarts_the_chip_less_and_less() {
    let _c = clock();
    WEAK.set(true);
    let run = std::panic::catch_unwind(|| {
        with_node(L20, true, 1, async |n: &mut Node| {
            n.run(3_000, 5).await;
            let own = n.send(true);
            n.run(3_600_000, 20).await;
            let restarts = n.ctl.restarts();
            assert_eq!(restarts.1, RadioFault::ChipReset);
            assert!((100..150).contains(&restarts.0), "{restarts:?} in an hour");
            // A better supply, and it goes out.
            WEAK.set(false);
            n.run(40_000, 20).await;
            assert_eq!(n.sent, [own]);
        });
    });
    WEAK.set(false);
    run.unwrap();
}

// ----------------------------------------------------------------------------------- stuck buses

/// MISO sticks at a byte in RX, for ever. The node must see it, not spin, and come back.
fn stuck_bytes(kind: Kind, bytes: &[u8]) {
    let _c = clock();
    let mut bad = Vec::new();
    for &byte in bytes {
        for dio in [None, Some(false), Some(true)] {
            let run = std::panic::AssertUnwindSafe(|| {
                with_node(kind, true, 1, async |n: &mut Node| {
                    n.run(3_000, 5).await;
                    n.bus
                        .borrow_mut()
                        .inject(Fault::Stuck(1 << 40, byte, false));
                    n.bus.borrow_mut().dio = dio;
                    n.run(60_000, 20).await;
                    let noticed = n.ctl.restarts().0 > 0;
                    n.bus.borrow_mut().stuck = None;
                    n.bus.borrow_mut().dio = None;
                    n.run(46_000, 20).await;
                    let core_up = n.bus.borrow_mut().core.mode == Mode::Rx;
                    (noticed, core_up && n.port.is_in_recv_mode())
                })
            });
            match std::panic::catch_unwind(run) {
                Ok((true, true)) => {}
                Ok((noticed, back)) => bad.push(format!(
                    "{byte:#04x}, DIO {dio:?}: noticed {noticed}, back {back}"
                )),
                Err(_) => bad.push(format!("{byte:#04x}, DIO {dio:?}: SPINS")),
            }
        }
    }
    println!("{}", bad.join("\n"));
    assert!(
        bad.is_empty(),
        "{kind:?}: {} of {}",
        bad.len(),
        3 * bytes.len()
    );
}

#[test]
fn sx1262_bus_stuck_at_a_byte_is_noticed() {
    // Silent buses, the bytes that read as a sound chip's OCP or status, and some of the others.
    let some = [0x00, 0xFF, 0x38, 0x18, 0x22, 0x32, 0x42, 0x52, 0x54, 0x62];
    stuck_bytes(
        SX,
        &Vec::from_iter(some.into_iter().chain((1..0xFF).step_by(23))),
    );
}
#[test]
#[ignore = "a quarter of a minute: every byte"]
fn sx1262_bus_stuck_at_any_byte_is_noticed() {
    stuck_bytes(SX, &Vec::from_iter(0..=0xFF));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr1110_bus_stuck_at_a_byte_is_noticed() {
    // But those that say RX and name no reset.
    let says_rx = |b: &u8| b >> 1 & 7 == 4 && !(1..=4).contains(&(b >> 4));
    stuck_bytes(L11, &Vec::from_iter((0..=0xFF).filter(|b| !says_rx(b))));
}
#[test]
#[ignore = "minutes: a fault at every transaction of every scene"]
fn lr2021_bus_stuck_at_a_byte_is_noticed() {
    // As above.
    let says_rx = |b: &u8| b & 7 == 4 && !(1..=2).contains(&(b >> 4));
    stuck_bytes(L20, &Vec::from_iter((0..=0xFF).filter(|b| !says_rx(b))));
}

/// DIO1 stuck high in duty cycle on a bus that works: nothing to restart, but the receiver must not
/// be started again without end. Frames come through again once the line is free.
#[test]
fn sx1262_dio1_stuck_high_in_duty_cycle_costs_little() {
    let _c = clock();
    with_node(SX, true, 1, async |n: &mut Node| {
        n.set_dc(true);
        n.run(3_000, 5).await;
        n.bus.borrow_mut().dio = Some(true);
        n.run(5_000, 1).await;
        let before = n.bus.borrow().n;
        n.run(60_000, 1).await;
        let per_min = n.bus.borrow().n - before;
        assert!(per_min < 3_000, "{per_min} transactions a minute");
        // One for the calibration CADs, which cannot finish. Then they stop.
        assert_eq!(n.ctl.restarts(), (1, RadioFault::Cad));
        n.bus.borrow_mut().dio = None;
        n.run(1_100, 1).await;
        let heard = n.hear(130, 200);
        n.run(500, 1).await;
        assert!(n.got.contains(&heard) && n.ctl.rx_duty_cycle_active());
    });
}

// ------------------------------------------------------------------------------------ dead for long

/// Without power for more than an hour, NRESET without effect, with settings changed meanwhile.
#[test]
fn a_chip_that_is_dead_for_long_costs_little_and_comes_back() {
    let _c = clock();
    for kind in [SX, L11, L20] {
        for (miso, busy) in [(0x00, false), (0xFF, true)] {
            for dc in [false, true] {
                if dc && kind != SX {
                    continue;
                }
                let what = format!("{kind:?}, MISO {miso:#x}, BUSY {busy}, dc {dc}");
                let rx = golden(kind, true, changed(), false, dc).1;
                with_node(kind, true, 1, async |n: &mut Node| {
                    n.set_dc(dc);
                    n.run(3_000, 5).await;
                    n.bus.borrow_mut().inject(Fault::Off(3_000_000, miso, busy));
                    n.run(60_000, 20).await;
                    assert!(n.ctl.restarts().0 > 0, "{what}: not noticed in 60 s");
                    let own = n.send(true);
                    n.set_gain(false);
                    n.set(changed());
                    n.run(600_000, 20).await;
                    let (t, n0, r0) = (us(), n.bus.borrow().n, n.ctl.restarts().0);
                    n.run(1_800_000, 100).await;
                    let secs = (us() - t) / 1_000_000;
                    let per_min = u64::from(n.bus.borrow().n - n0) * 60 / secs;
                    let tries = n.ctl.restarts().0 - r0;
                    println!(
                        "{what}: {per_min} transactions a minute, {tries} restarts in half an hour"
                    );
                    assert!(per_min < 600, "{what}: spins");
                    assert!((30..=60).contains(&tries), "{what}");
                    // Not in the pauses. A try takes up to 10 s when BUSY is high.
                    for _ in 0..150 {
                        if n.ctl.is_busy() {
                            n.run(100, 100).await;
                        }
                    }
                    assert!(!n.ctl.is_busy(), "{what}: keeps the CPU awake");
                    assert!(n.sent.is_empty() && !n.ctl.in_force(), "{what}");
                    while n.bus.borrow_mut().core.unpowered().is_some() {
                        n.run(1_000, 100).await;
                    }
                    n.run(42_000, 20).await;
                    assert!(n.receives(&rx), "{what}: not back 42 s after its power");
                    assert_eq!(n.sent, [own], "{what}: the waiting frame");
                    assert_eq!(n.ctl.running_config(), Some(changed()), "{what}");
                });
            }
        }
    }
}

/// Power-off of the node while its radio is dead or being restarted ends the retries.
#[test]
fn sleep_during_a_restart_leaves_the_chip_alone() {
    let _c = clock();
    for kind in [SX, L11, L20] {
        for wait in (0..60_000).step_by(5_100) {
            with_node(kind, true, 1, async |n: &mut Node| {
                n.run(3_000, 5).await;
                n.bus.borrow_mut().inject(Fault::Off(90_000, 0, false));
                n.run(wait, 20).await;
                n.ctl.sleep();
                n.run(20_000, 20).await;
                assert!(n.ctl.is_slept(), "{kind:?} after {wait} ms");
                let c = (n.bus.borrow().n, n.bus.borrow().core.pulses);
                n.run(120_000, 100).await;
                let after = (n.bus.borrow().n, n.bus.borrow().core.pulses);
                assert_eq!(c, after, "{kind:?} after {wait} ms: the chip is touched");
                // It draws no power then, whether it took the sleep command or not.
                let held = n.bus.borrow().core.held;
                assert!(held, "{kind:?} after {wait} ms: not in reset");
            });
        }
    }
}

// ------------------------------------------------------------------------------------------- count

/// New settings do not take on a chip that was reset. It is restarted for that at once, not after some
/// tries for a reason that is not the right one.
#[test]
fn new_settings_find_a_reset_chip_at_once() {
    let _c = clock();
    for kind in [SX, L11, L20] {
        for tcxo in [true, false] {
            let what = format!("{kind:?}, TCXO {tcxo}");
            let rx = golden(kind, tcxo, changed(), true, false).1;
            with_node(kind, tcxo, 1, async |n: &mut Node| {
                n.run(3_000, 5).await;
                n.bus.borrow_mut().inject(Fault::Dip);
                n.run(300, 5).await;
                n.set(changed());
                n.run(700, 1).await;
                assert_eq!(n.ctl.restarts(), (1, RadioFault::ChipReset), "{what}");
                assert!(n.receives(&rx), "{what}");
            });
        }
    }
}

/// A chip that hangs while the settings change: the driver's own reset must be counted too.
#[test]
fn every_restart_is_counted_once() {
    let _c = clock();
    let mut bad = Vec::new();
    for kind in [SX, L11, L20] {
        for f in [Fault::Dip, Fault::Hang] {
            let (shown, pulses) = with_node(kind, true, 1, async |n: &mut Node| {
                n.run(3_000, 5).await;
                let before = n.bus.borrow().core.pulses;
                for _ in 0..2 {
                    n.bus.borrow_mut().inject(f);
                    n.set(changed());
                    // Longer than the time within which a relapse is paused for.
                    n.run(400_000, 20).await;
                }
                assert_eq!(n.bus.borrow_mut().core.mode, Mode::Rx);
                (n.ctl.restarts().0, n.bus.borrow().core.pulses - before)
            });
            println!("{kind:?}, {f:?} x 2: shows {shown}, {pulses} pulses");
            if shown != 2 {
                bad.push(format!("{kind:?}, {f:?} x 2: shows {shown}"));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

// ----------------------------------------------------------------------------------------- healthy

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
    fn modem(&mut self) -> ModemConfig {
        ModemConfig {
            freq_hz: [869_618_000, 868_100_000, 915_000_000, 433_500_000][self.below(4) as usize],
            bw_hz: [62_500, 125_000, 250_000][self.below(3) as usize],
            sf: 7 + self.below(4) as u8,
            cr: 5 + self.below(4) as u8,
            tx_power_dbm: 2 + self.below(21) as i8,
            sync_word: [0x12, 0x34][self.below(2) as usize],
            preamble_len: 32,
        }
    }
}

/// One random thing a node does.
async fn random_act(n: &mut Node, r: &mut Rng, kind: Kind) {
    match r.below(12) {
        0..=2 => {
            n.send(true);
        }
        3 => {
            n.send(false);
        }
        4..=6 => {
            if n.bus.borrow().core.frame.is_none() {
                let (preamble, body) = (100 + r.below(100), 20 + r.below(1_500));
                n.hear(preamble, body);
            }
        }
        7 => {
            let m = r.modem();
            n.set(m);
        }
        8 => {
            let on = r.below(2) == 0;
            n.set_gain(on);
        }
        9 if kind == SX => {
            let on = r.below(2) == 0;
            n.set_dc(on);
        }
        9 => n.ctl.recalibrate(),
        10 => n.ctl.reset_agc(),
        _ => n.port.recover_rx_state(),
    }
}

/// Random operations, with `faults` among them; then the node must work with the last settings.
fn random(kind: Kind, seed: u64, faults: &[Fault], slow: u64) -> Vec<String> {
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut seen = with_node(kind, true, slow, async |n: &mut Node| {
        n.run(2_000, 1).await;
        let pulses = n.bus.borrow().core.pulses;
        let mut log = Vec::new();
        for _ in 0..12 {
            for _ in 0..1 + r.below(4) {
                random_act(n, &mut r, kind).await;
                let ms = [0, 3, 40, 300, 2_000][r.below(5) as usize];
                n.run(ms + 1, 1).await;
            }
            if !faults.is_empty() && r.below(4) == 0 {
                let f = faults[r.below(faults.len() as u64) as usize];
                let at = n.bus.borrow().n + 1 + r.below(60) as u32;
                log.push(format!("{f:?} at {at}, {} ms", us() / 1000));
                n.bus.borrow_mut().plan.push((at, f));
                random_act(n, &mut r, kind).await;
                n.run(300, 1).await;
            }
            let gap = r.below(20_000);
            n.run(gap, 10).await;
        }
        n.bus.borrow_mut().plan.clear();
        // The last pause may be 32 s, the detection 40 s.
        n.run(if faults.is_empty() { 8_000 } else { 90_000 }, 20)
            .await;
        let out = n.send(true);
        n.run(6_000, 1).await;
        let heard = n.hear(150, 100);
        n.run(500, 1).await;
        let mut bad = Vec::new();
        if !n.sent.contains(&out) {
            bad.push("PROOF: a frame does not go out".into());
        }
        if !n.got.contains(&heard) {
            bad.push("PROOF: a frame is not received".into());
        }
        let after = n.bus.borrow_mut().core.rx_view();
        let mut s = Seen::of(n, pulses, 0, bad);
        s.reason = format!("{} {}", s.reason, log.join(", "));
        (s, after, n.cfg(), n.gain, n.dc)
    });
    let want = golden(
        kind,
        true,
        seen.2,
        seen.3,
        seen.4 && !seen.1.contains_key(&0x9F),
    )
    .1;
    let d = diff(&seen.1, &want);
    if !d.is_empty() && !seen.4 {
        seen.0.bad.push(format!("SETTINGS after all: {d}"));
    }
    let more = judge_air(kind, true, &seen.0);
    seen.0.bad.extend(more);
    let only_harmless = faults.iter().all(|f| f.harmless());
    if only_harmless && (seen.0.restarts > 0 || seen.0.pulses > 0) {
        seen.0.bad.push("RESTARTED although healthy".into());
    }
    if (seen.0.restarts > 0) != (seen.0.pulses > 0) {
        seen.0.bad.push("COUNT".into());
    }
    let why = seen.0.reason;
    seen.0
        .bad
        .into_iter()
        .map(|b| format!("{b} [{why}]"))
        .collect()
}

/// With fixed seeds. Those of an LR2021 found a short frame that was sent twice.
fn randoms(kinds: &[Kind], faults: &[Fault], slow: u64) {
    let _c = clock();
    let mut bad = Vec::new();
    for &kind in kinds {
        let seeds = match std::env::var("QA_SEEDS") {
            Ok(n) => 1..=n.parse().unwrap(),
            Err(_) if kinds.len() > 1 => 1..=2,
            Err(_) => 9..=13,
        };
        for seed in seeds {
            let run = std::panic::AssertUnwindSafe(|| random(kind, seed, faults, slow));
            let found = std::panic::catch_unwind(run).unwrap_or_else(|_| vec!["PANIC".into()]);
            bad.extend(
                found
                    .into_iter()
                    .map(|b| format!("{kind:?} seed {seed}: {b}")),
            );
        }
    }
    println!("{}", bad.join("\n"));
    assert!(bad.is_empty(), "{} failures", bad.len());
}

#[test]
fn random_operations_never_restart_a_healthy_radio() {
    randoms(&[SX, L11, L20], &[], 1);
}
/// BUSY at several times the typical times: 17 ms for a calibration, 26 ms for a TCXO start.
#[test]
fn random_operations_with_a_slow_busy_line_never_restart_a_healthy_radio() {
    randoms(&[SX, L11, L20], &[], 5);
}
#[test]
fn random_operations_with_single_bad_transactions_never_restart_the_radio() {
    randoms(&[SX, L11, L20], &GLITCHES, 1);
}
#[test]
fn sx1262_random_operations_and_faults_end_in_a_working_radio() {
    randoms(&[SX], &[LOSSES.as_slice(), &STICKS].concat(), 1);
}
#[test]
fn lr1110_random_operations_and_faults_end_in_a_working_radio() {
    randoms(&[L11], &[LOSSES.as_slice(), &STICKS].concat(), 1);
}
#[test]
fn lr2021_random_operations_and_faults_end_in_a_working_radio() {
    randoms(&[L20], &[LOSSES.as_slice(), &STICKS].concat(), 1);
}

#[test]
fn load_restarts_nothing() {
    loads(3);
}
#[test]
#[ignore = "half a minute: an hour of each load"]
fn an_hour_of_load_restarts_nothing() {
    loads(60);
}

/// So many minutes of a channel that is always busy, of frames that never end, of sends back to back
/// and of settings that change.
fn loads(minutes: u64) {
    let _c = clock();
    for kind in [SX, L11, L20] {
        for dc in [false, true] {
            if dc && kind != SX {
                continue;
            }
            for load in 0..4 {
                let what = format!("{kind:?}, dc {dc}, load {load}");
                with_node(kind, true, 1, async |n: &mut Node| {
                    n.set_dc(dc);
                    n.run(3_000, 5).await;
                    let start = us();
                    let mut frames = Vec::new();
                    while us() - start < minutes * 60_000_000 {
                        match load {
                            // Every CAD hears something, and the RSSI is far above the floor.
                            0 => {
                                n.bus.borrow_mut().core.channel_busy = true;
                                n.bus.borrow_mut().core.rssi = 120;
                                n.port.trigger_noise_floor_calibrate(14);
                                if n.queue.is_empty() {
                                    n.send(true);
                                }
                                n.run(20_000, 10).await;
                            }
                            // Frames of 1.6 s, one after the other.
                            1 => {
                                frames.push(n.hear(150, 1_450));
                                n.run(1_640, 10).await;
                            }
                            // The queue is never empty.
                            2 => {
                                for _ in 0..4 {
                                    n.send(true);
                                }
                                n.run(1_800, 10).await;
                            }
                            // The settings change every 7 s, in the middle of a reception.
                            _ => {
                                n.hear(150, 600);
                                n.run(300, 5).await;
                                n.set(if n.asked.len().is_multiple_of(2) {
                                    modem(8)
                                } else {
                                    changed()
                                });
                                n.run(6_700, 20).await;
                            }
                        }
                    }
                    let b = n.bus.borrow();
                    assert_eq!(n.ctl.restarts(), (0, RadioFault::None), "{what}");
                    assert_eq!(b.core.pulses, if kind == L20 { 2 } else { 1 }, "{what}");
                    if load == 1 {
                        let lost = frames.iter().filter(|f| !n.got.contains(f)).count();
                        println!("{what}: {lost} of {} frames lost", frames.len());
                        assert_eq!(lost, 0, "{what}");
                    }
                    if load == 2 {
                        println!("{what}: {} sent, {} failed", n.sent.len(), n.failed.len());
                        assert!(n.failed.is_empty(), "{what}");
                    }
                });
            }
        }
    }
}

// --------------------------------------------------------------------------- all that a user sets

/// Gain, threshold, duty cycle and the modem as changed after the start hold after a repair, also
/// when they are changed while the chip is away.
#[test]
fn settings_changed_before_or_during_an_outage_hold_after_it() {
    let _c = clock();
    for kind in [SX, L11, L20] {
        for during in [false, true] {
            for f in [Fault::Dip, Fault::Off(50_000, 0, false), Fault::Hang] {
                let dc = kind == SX;
                let what = format!("{kind:?}, during {during}, {f:?}");
                let rx = golden(kind, true, changed(), false, dc).1;
                with_node(kind, true, 1, async |n: &mut Node| {
                    let change = |n: &mut Node| {
                        n.set_gain(false);
                        n.set_dc(dc);
                        n.port.trigger_noise_floor_calibrate(14);
                        n.set(changed());
                    };
                    n.run(3_000, 5).await;
                    if !during {
                        change(n);
                        n.run(40_000, 10).await;
                    }
                    n.bus.borrow_mut().inject(f);
                    n.run(10_000, 10).await;
                    if during {
                        change(n);
                    }
                    n.run(130_000, 20).await;
                    let mut left = 100;
                    while !n.receives(&rx) && left > 0 {
                        n.run(20, 1).await;
                        left -= 1;
                    }
                    let got = n.bus.borrow().core.rx_view();
                    assert!(left > 0, "{what}: {}", diff(&got, &rx));
                    assert_eq!(n.ctl.rx_duty_cycle_active(), dc, "{what}");
                    assert!(n.ctl.restarts().0 > 0, "{what}");
                    if !dc {
                        // 50 dB above the floor: the threshold holds the frame back.
                        n.bus.borrow_mut().core.rssi = 100;
                        n.send(true);
                        n.run(3_000, 5).await;
                        assert!(n.sent.is_empty(), "{what}: the threshold is gone");
                        n.bus.borrow_mut().core.rssi = 220;
                        n.run(3_000, 5).await;
                        assert_eq!(n.sent.len(), 1, "{what}");
                    }
                });
            }
        }
    }
}

/// How long a node is deaf after its chip was reset, by the moment of the reset within the sample
/// interval, with nothing to send. Documented: up to about 40 s at 15 s.
#[test]
fn a_quiet_node_finds_a_reset_within_the_documented_time() {
    let _c = clock();
    for kind in [SX, L11, L20] {
        for dc in [false, true] {
            if dc && kind != SX {
                continue;
            }
            let longest = Cell::new(0);
            for offset in (0..16_000).step_by(1_000) {
                with_node(kind, true, 1, async |n: &mut Node| {
                    n.set_dc(dc);
                    n.run(20_000 + offset, 10).await;
                    n.bus.borrow_mut().inject(Fault::Dip);
                    let t = us();
                    while n.ctl.restarts().0 == 0 {
                        n.run(20, 20).await;
                        assert!(us() - t < 60_000_000, "{kind:?}, dc {dc}, {offset}");
                    }
                    longest.set(longest.get().max((us() - t) / 1000));
                });
            }
            println!("{kind:?}, dc {dc}: {} ms at most", longest.get());
            assert!(
                longest.get() <= 42_000,
                "{kind:?}, dc {dc}: {} ms",
                longest.get()
            );
        }
    }
}

/// As above on a node that has something to send every so many seconds, from the moment of the reset.
fn found_with_traffic(kind: Kind) {
    let _c = clock();
    let mut bad = Vec::new();
    for every in [10_000, 30_000, 60_000, 3_600_000] {
        let (mut longest, mut never) = (0, 0);
        for offset in (0..16_000).step_by(4_000) {
            let took = with_node(kind, true, 1, async |n: &mut Node| {
                n.run(20_000 + offset, 10).await;
                n.bus.borrow_mut().inject(Fault::Dip);
                let t = us();
                while n.ctl.restarts().0 == 0 && us() - t < 3_600_000_000 {
                    if ((us() - t) / 1000).is_multiple_of(every) {
                        n.send(true);
                    }
                    n.run(20, 20).await;
                }
                (n.ctl.restarts().0 > 0).then(|| (us() - t) / 1000)
            });
            match took {
                Some(ms) => longest = longest.max(ms),
                None => never += 1,
            }
        }
        println!(
            "{kind:?}, a frame every {every} ms: {longest} ms at most, {never} of 4 not in an hour"
        );
        if longest > 42_000 || never > 0 {
            bad.push(format!("every {every} ms: {longest} ms, {never} never"));
        }
    }
    assert!(bad.is_empty(), "{kind:?}: {bad:#?}");
}
#[test]
fn sx1262_with_traffic_a_reset_is_found_within_the_documented_time() {
    found_with_traffic(SX);
}
#[test]
fn lr1110_with_traffic_a_reset_is_found_within_the_documented_time() {
    found_with_traffic(L11);
}
#[test]
fn lr2021_with_traffic_a_reset_is_found_within_the_documented_time() {
    found_with_traffic(L20);
}

/// No radio at boot: it is taken up when it comes, with the settings asked for meanwhile.
#[test]
fn a_chip_that_is_dead_at_boot_is_taken_up_ten_minutes_later() {
    let _c = clock();
    for kind in [SX, L11, L20] {
        for (miso, busy) in [(0x00, false), (0xFF, false), (0xFF, true)] {
            let what = format!("{kind:?}, MISO {miso:#x}, BUSY {busy}");
            let rx = golden(kind, true, changed(), false, false).1;
            MockDriver::get().reset();
            with_node(kind, true, 1, async |n: &mut Node| {
                n.bus.borrow_mut().inject(Fault::Off(600_000, miso, busy));
                n.run(500_000, 50).await;
                n.set_gain(false);
                n.set(changed());
                while n.bus.borrow_mut().core.unpowered().is_some() {
                    n.run(1_000, 100).await;
                }
                n.run(42_000, 20).await;
                assert!(n.receives(&rx), "{what}: not back 42 s after its power");
                let r = n.ctl.restarts().0;
                assert!(r > 20, "{what}: {r} restarts");
                let p = n.send(true);
                n.run(3_000, 5).await;
                assert_eq!(n.sent, [p], "{what}");
            });
        }
    }
}

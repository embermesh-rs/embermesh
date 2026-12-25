//! Driver tests against a command-level fake LR1110.
//!
//! The fake decodes every NSS window: command windows are logged byte for
//! byte, an answer window is served from the last read command (stat1, then
//! the data), and a bare window with no read pending is GetStatus (stat1,
//! stat2, IRQ word). It asserts the host clocks only 0x00 while reading, never
//! commands a sleeping chip, and never sends SetRxBoosted before a frequency.
//! Like the silicon, it raises CMD_ERROR on a ClearIrq whose mask leaves that
//! bit out, and on SetRxBoosted.

extern crate std;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::vec::Vec;

use core::convert::Infallible;
use embassy_futures::block_on;
use embedded_hal::digital::{ErrorType, OutputPin};
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::{self, Operation, SpiDevice};

use super::regs::*;
use super::*;
use crate::types::Tcxo;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Frame {
    /// A command window, MOSI bytes.
    Cmd(Vec<u8>),
    /// A GetStatus direct read.
    Status,
    /// A clockless NSS wake pulse.
    Wake,
}

const OK: u8 = 2;
const DATA: u8 = 3;

struct Fake {
    log: Vec<Frame>,
    pending: Option<(u16, Vec<u8>)>,
    /// Upcoming answer windows that lose the BUSY race (stat CMD_OK, status stream).
    stale: usize,
    /// Every answer to this opcode loses the BUSY race.
    stale_op: Option<u16>,
    /// Every MISO byte reads this (chip absent).
    absent: Option<u8>,
    irq: u32,
    dio_mask: u32,
    errors: u16,
    /// Error bits Calibrate raises.
    calib_errors: u16,
    last_status: u8,
    mode: u8,
    /// Stat2 bits 7:4: 2 after NRESET, until GetStatus is sent as a command.
    cause: u8,
    /// It stays all the same.
    cause_sticks: bool,
    from_flash: bool,
    version: [u8; 4],
    freq_set: bool,
    rx_buf: Vec<u8>,
    rx_len: u8,
    rx_start: u8,
    header_info: u8,
    pkt_status: [u8; 3],
    tx_buf: Vec<u8>,
    rssi: u8,
    cad_result: Option<bool>,
    /// SetRx calls that leave the chip in standby.
    rx_entry_fails: usize,
    busy_stuck: bool,
    sleeping: bool,
    reset_log: Vec<bool>,
    /// GetStatus reads return all ones (MISO floating high).
    status_ones: bool,
    /// Only so many do.
    ones_left: usize,
}

type Shared = Rc<RefCell<Fake>>;

fn op_of(w: &[u8]) -> u16 {
    u16::from_be_bytes([w[0], w[1]])
}

impl Fake {
    fn lr1110() -> Shared {
        Rc::new(RefCell::new(Fake {
            log: Vec::new(),
            pending: None,
            stale: 0,
            stale_op: None,
            absent: None,
            irq: 0,
            dio_mask: 0,
            errors: 0,
            calib_errors: 0,
            last_status: OK,
            mode: 1,
            cause: 1,
            cause_sticks: false,
            from_flash: true,
            // Hardware 0x22, LR1110, firmware 3.7 (seen in the field).
            version: [0x22, 0x01, 0x03, 0x07],
            freq_set: false,
            rx_buf: (0..=255u8).collect(),
            rx_len: 0,
            rx_start: 0,
            header_info: 0x11,
            pkt_status: [0x50, 0xF6, 0x60],
            tx_buf: Vec::new(),
            rssi: 0,
            cad_result: None,
            rx_entry_fails: 0,
            busy_stuck: false,
            sleeping: false,
            reset_log: Vec::new(),
            status_ones: false,
            ones_left: 0,
        }))
    }

    fn reset(&mut self) {
        self.mode = 1;
        self.cause = 2;
        // A TCXO board latches HF_XOSC_START at reset.
        self.errors = 1 << 5;
        self.irq = 0;
        self.dio_mask = 0;
        self.sleeping = false;
        self.pending = None;
        self.freq_set = false;
    }

    fn stat1(&self, cmd_status: u8) -> u8 {
        (cmd_status << 1) | u8::from(self.irq != 0)
    }

    fn stat2(&self) -> u8 {
        self.cause << 4 | (self.mode << 1) | u8::from(self.from_flash)
    }

    fn status_stream(&self, cmd_status: u8) -> Vec<u8> {
        let mut s = std::vec![self.stat1(cmd_status), self.stat2()];
        s.extend(self.irq.to_be_bytes());
        s
    }

    fn apply(&mut self, w: &[u8]) {
        assert!(!self.sleeping, "command {w:02x?} to a sleeping chip");
        let op = op_of(w);
        let a = &w[2..];
        self.last_status = OK;
        let read = |f: &mut Fake, data: Vec<u8>| {
            f.pending = Some((op, data));
            f.last_status = DATA;
        };
        match op {
            GET_STATUS if !self.cause_sticks => self.cause = 0,
            GET_VERSION => read(self, self.version.to_vec()),
            GET_ERRORS => read(self, self.errors.to_be_bytes().to_vec()),
            CLEAR_ERRORS => self.errors = 0,
            CALIBRATE => self.errors |= self.calib_errors,
            SET_DIO_IRQ_PARAMS => {
                assert_eq!(a.len(), 8);
                self.dio_mask = u32::from_be_bytes([a[0], a[1], a[2], a[3]]);
            }
            CLEAR_IRQ => {
                let mask = u32::from_be_bytes([a[0], a[1], a[2], a[3]]);
                self.irq &= !mask;
                if mask & IRQ_CMD_ERROR == 0 {
                    self.irq |= IRQ_CMD_ERROR;
                }
            }
            SET_SLEEP => {
                self.sleeping = true;
                self.mode = 0;
            }
            SET_STANDBY => self.mode = 1,
            SET_RF_FREQUENCY => self.freq_set = true,
            SET_RX_BOOSTED => {
                assert!(self.freq_set, "SetRxBoosted before a frequency");
                self.irq |= IRQ_CMD_ERROR;
            }
            SET_RX => {
                if self.rx_entry_fails > 0 {
                    self.rx_entry_fails -= 1;
                } else {
                    self.mode = 4;
                }
            }
            SET_TX => self.mode = 5,
            SET_CAD => {
                self.mode = 1;
                if let Some(det) = self.cad_result {
                    self.irq |= IRQ_CAD_DONE | if det { IRQ_CAD_DETECTED } else { 0 };
                }
            }
            GET_LORA_RX_HEADER_INFOS => read(self, std::vec![self.header_info]),
            GET_RX_BUFFER_STATUS => read(self, std::vec![self.rx_len, self.rx_start]),
            GET_PACKET_STATUS => read(self, self.pkt_status.to_vec()),
            READ_BUFFER8 => {
                let (start, len) = (usize::from(a[0]), usize::from(a[1]));
                assert!(start + len <= 256, "RX buffer over-read");
                read(self, self.rx_buf[start..start + len].to_vec());
            }
            WRITE_BUFFER8 => self.tx_buf = a.to_vec(),
            GET_RSSI_INST => read(self, std::vec![self.rssi]),
            _ => {}
        }
    }

    /// The MISO stream for a window with no command bytes.
    fn answer(&mut self) -> Vec<u8> {
        match self.pending.take() {
            Some((op, data)) => {
                if self.stale > 0 || self.stale_op == Some(op) {
                    self.stale = self.stale.saturating_sub(1);
                    let mut s = self.status_stream(OK);
                    s.resize(1 + data.len().max(5), 0);
                    return s;
                }
                let mut s = std::vec![self.stat1(DATA)];
                s.extend(data);
                s
            }
            None => {
                self.log.push(Frame::Status);
                let once = self.ones_left > 0;
                self.ones_left = self.ones_left.saturating_sub(1);
                if self.status_ones || once {
                    return std::vec![0xFF; 6];
                }
                self.status_stream(self.last_status)
            }
        }
    }

    fn cmds(&self) -> Vec<Vec<u8>> {
        self.log
            .iter()
            .filter_map(|f| match f {
                Frame::Cmd(c) => Some(c.clone()),
                _ => None,
            })
            .collect()
    }

    fn ops(&self) -> Vec<u16> {
        self.cmds().iter().map(|c| op_of(c)).collect()
    }

    fn count(&self, op: u16) -> usize {
        self.ops().iter().filter(|&&o| o == op).count()
    }
}

const SLEEP_OP: [u8; 2] = SET_SLEEP.to_be_bytes();

struct Spi(Shared);

impl spi::ErrorType for Spi {
    type Error = Infallible;
}

impl SpiDevice for Spi {
    async fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), Infallible> {
        let mut f = self.0.borrow_mut();
        let mut w = Vec::new();
        let mut stream: Option<VecDeque<u8>> = None;
        let mut wake = true;
        for op in ops.iter_mut() {
            match op {
                Operation::Write(b) => {
                    wake = false;
                    w.extend_from_slice(b);
                }
                // A command that has its own window: the status comes out behind it.
                Operation::TransferInPlace(buf) if w.is_empty() && buf.starts_with(&SLEEP_OP) => {
                    wake = false;
                    w.extend_from_slice(buf);
                    let s = f.status_stream(f.last_status);
                    for (b, s) in buf.iter_mut().zip(s.into_iter().chain([0; 8])) {
                        *b = f.absent.unwrap_or(s);
                    }
                }
                Operation::TransferInPlace(buf) => {
                    wake = false;
                    assert!(
                        buf.iter().all(|&b| b == 0),
                        "host clocked non-NOP bytes while reading"
                    );
                    assert!(w.is_empty(), "read in a command window");
                    if let Some(v) = f.absent {
                        buf.fill(v);
                        continue;
                    }
                    let s = stream.get_or_insert_with(|| f.answer().into());
                    for b in buf.iter_mut() {
                        *b = s.pop_front().unwrap_or(0);
                    }
                }
                Operation::DelayNs(_) => {}
                _ => panic!("unexpected SPI operation"),
            }
        }
        if wake {
            f.sleeping = false;
            f.log.push(Frame::Wake);
        } else if !w.is_empty() {
            if f.absent.is_none() {
                f.apply(&w);
            }
            f.log.push(Frame::Cmd(w));
        } else if f.absent.is_some() {
            f.log.push(Frame::Status);
        }
        Ok(())
    }
}

struct Busy(Shared);
struct IrqPin(Shared);
struct Reset(Shared);
struct NoDelay;

impl ErrorType for Busy {
    type Error = Infallible;
}
impl ErrorType for IrqPin {
    type Error = Infallible;
}
impl ErrorType for Reset {
    type Error = Infallible;
}

async fn pending() -> Result<(), Infallible> {
    core::future::pending().await
}

impl Wait for Busy {
    async fn wait_for_high(&mut self) -> Result<(), Infallible> {
        pending().await
    }
    async fn wait_for_low(&mut self) -> Result<(), Infallible> {
        // BUSY is high in sleep.
        let stuck = {
            let f = self.0.borrow();
            f.busy_stuck || f.sleeping
        };
        if stuck { pending().await } else { Ok(()) }
    }
    async fn wait_for_rising_edge(&mut self) -> Result<(), Infallible> {
        pending().await
    }
    async fn wait_for_falling_edge(&mut self) -> Result<(), Infallible> {
        pending().await
    }
    async fn wait_for_any_edge(&mut self) -> Result<(), Infallible> {
        pending().await
    }
}

impl Wait for IrqPin {
    async fn wait_for_high(&mut self) -> Result<(), Infallible> {
        let high = {
            let f = self.0.borrow();
            f.irq & f.dio_mask != 0
        };
        if high { Ok(()) } else { pending().await }
    }
    async fn wait_for_low(&mut self) -> Result<(), Infallible> {
        pending().await
    }
    async fn wait_for_rising_edge(&mut self) -> Result<(), Infallible> {
        pending().await
    }
    async fn wait_for_falling_edge(&mut self) -> Result<(), Infallible> {
        pending().await
    }
    async fn wait_for_any_edge(&mut self) -> Result<(), Infallible> {
        pending().await
    }
}

impl OutputPin for Reset {
    fn set_low(&mut self) -> Result<(), Infallible> {
        self.0.borrow_mut().reset_log.push(false);
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Infallible> {
        let mut f = self.0.borrow_mut();
        f.reset_log.push(true);
        f.reset();
        Ok(())
    }
}

impl DelayNs for NoDelay {
    async fn delay_ns(&mut self, _ns: u32) {}
}

type Dut = Lr1110<Spi, Busy, IrqPin, Reset, NoDelay>;

/// The Seeed T1000-E wiring.
const BOARD: Lr1110Config = Lr1110Config {
    rf_switch: RfSwitchConfig {
        enable: 0x0F,
        standby: 0x00,
        rx: 0x09,
        tx: 0x0B,
        tx_hp: 0x0A,
        tx_hf: 0x00,
        gnss: 0x04,
        wifi: 0x00,
    },
    rx_boosted: true,
    pa_duty_cycle: 4,
    pa_hp_sel: 7,
};

const HW: LoraHwCaps = LoraHwCaps {
    chip: LoraChipKind::Lr1110,
    tcxo: Some(Tcxo {
        mv: 1600,
        startup_us: 5000,
    }),
    dio2_rf_switch: false,
    rx_tx_enable_pins: false,
    max_power_dbm: 22,
    regulator_dcdc: true,
    pa_mode: crate::types::PaMode::Table,
};

fn dut(f: &Shared) -> Dut {
    Lr1110::new(
        Spi(f.clone()),
        Lr1110Pins {
            busy: Busy(f.clone()),
            irq: IrqPin(f.clone()),
            reset: Reset(f.clone()),
        },
        NoDelay,
        BOARD,
    )
}

/// 869.618 MHz, SF8, 62.5 kHz, CR 4/5, 22 dBm, private sync word, preamble 16.
fn modem() -> ModemConfig {
    ModemConfig {
        freq_hz: 869_618_000,
        bw_hz: 62_500,
        sf: 8,
        cr: 5,
        tx_power_dbm: 22,
        sync_word: 0x12,
        preamble_len: 16,
    }
}

fn probed(f: &Shared) -> Dut {
    let mut d = dut(f);
    block_on(d.probe()).unwrap();
    f.borrow_mut().log.clear();
    d
}

fn initialised(f: &Shared) -> Dut {
    let mut d = probed(f);
    block_on(d.init(&HW)).unwrap();
    f.borrow_mut().log.clear();
    d
}

fn ready(f: &Shared) -> Dut {
    let mut d = initialised(f);
    block_on(d.configure(&modem())).unwrap();
    f.borrow_mut().log.clear();
    d
}

fn receiving(f: &Shared) -> Dut {
    let mut d = ready(f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().log.clear();
    d
}

fn c(b: &[u8]) -> Frame {
    Frame::Cmd(b.to_vec())
}

fn seq(f: &Shared) -> Vec<Frame> {
    f.borrow().log.clone()
}

const CLEAR_ALL: [u8; 6] = [0x01, 0x14, 0x0B, 0xFF, 0xCF, 0xFC];
const ACP: [u8; 14] = [
    0x01, 0x0C, 0x00, 0xF3, 0x00, 0x54, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
const SET_RX_CONT: [u8; 5] = [0x02, 0x09, 0xFF, 0xFF, 0xFF];
const STANDBY: [u8; 3] = [0x01, 0x1C, 0x00];
const CLEAR_RX_BUF: [u8; 2] = [0x01, 0x0B];

/// The RX modem programme for [`modem`], as literal bytes.
fn rx_programme() -> Vec<Frame> {
    std::vec![
        c(&[0x02, 0x0B, 0x33, 0xD5, 0x51, 0x50]),
        c(&[0x02, 0x0F, 0x08, 0x03, 0x01, 0x00]),
        c(&[0x02, 0x10, 0x00, 0x10, 0x00, 0xFF, 0x01, 0x00]),
        c(&[0x02, 0x2B, 0x12]),
        c(&[0x01, 0x13, 0x00, 0x00, 0x07, 0xEC, 0x00, 0x00, 0x00, 0x00]),
    ]
}

/// ClearIrq, ACP, SetRx continuous, GetStatus: entry into continuous RX.
fn rx_entry() -> Vec<Frame> {
    std::vec![c(&CLEAR_ALL), c(&ACP), c(&SET_RX_CONT), Frame::Status]
}

/// Raise IRQ bits on the fake.
fn raise(f: &Shared, raw: u32) {
    f.borrow_mut().irq |= raw;
}

// --- probe -------------------------------------------------------------

#[test]
fn probe_reads_version_twice_and_status() {
    let f = Fake::lr1110();
    let mut d = dut(&f);
    let info = block_on(d.probe()).unwrap();
    assert_eq!(
        info,
        ChipInfo {
            kind: LoraChipKind::Lr1110,
            version: 0x0307
        }
    );
    assert_eq!(f.borrow().reset_log, [false, true]);
    assert_eq!(seq(&f), [c(&[0x01, 0x01]), c(&[0x01, 0x01]), Frame::Status]);
    assert_eq!(
        d.version(),
        Some(Lr1110Version {
            hw: 0x22,
            use_case: 0x01,
            fw: 0x0307
        })
    );
    assert_eq!(d.mode, Mode::Standby);
}

#[test]
fn probe_retries_a_read_that_lost_the_busy_race() {
    // Three stale answers to the first read, two to the second: still found.
    let f = Fake::lr1110();
    f.borrow_mut().stale = 5;
    let mut d = dut(&f);
    assert_eq!(block_on(d.probe()).unwrap().version, 0x0307);
    assert_eq!(f.borrow().count(GET_VERSION), 6);

    // Every answer of the first cycle stale: the second cycle finds it.
    let f = Fake::lr1110();
    f.borrow_mut().stale = 6;
    let mut d = dut(&f);
    assert_eq!(block_on(d.probe()).unwrap().version, 0x0307);
    assert_eq!(f.borrow().count(GET_VERSION), 8);
    assert_eq!(f.borrow().reset_log, [false, true, false, true]);

    // Three cycles of stale answers: not found, with the stat1 seen.
    let f = Fake::lr1110();
    f.borrow_mut().stale = 18;
    let mut d = dut(&f);
    assert!(matches!(
        block_on(d.probe()),
        Err(Error::NotFound { stat1: 0x04, .. })
    ));
    assert_eq!(f.borrow().count(GET_VERSION), 18);
    assert_eq!(
        f.borrow().reset_log,
        [false, true, false, true, false, true]
    );
    assert_eq!(d.version(), None);
}

#[test]
fn probe_stops_at_once_on_bootloader_or_wrong_chip() {
    let f = Fake::lr1110();
    {
        let mut fk = f.borrow_mut();
        fk.version = [0x22, 0xDF, 0x01, 0x02];
        fk.from_flash = false;
    }
    assert!(matches!(
        block_on(dut(&f).probe()),
        Err(Error::Bootloader { .. })
    ));
    assert_eq!(f.borrow().reset_log, [false, true]);

    let f = Fake::lr1110();
    f.borrow_mut().version = [0x22, 0x02, 0x01, 0x01];
    assert!(matches!(
        block_on(dut(&f).probe()),
        Err(Error::NotFound { stat1: 0x06, .. })
    ));
    assert_eq!(f.borrow().reset_log, [false, true]);
}

#[test]
fn probe_rejects_absent_chip_without_writing() {
    for miso in [0x00u8, 0xFF] {
        let f = Fake::lr1110();
        f.borrow_mut().absent = Some(miso);
        let mut d = dut(&f);
        assert_eq!(
            block_on(d.probe()),
            Err(Error::NotFound {
                stat1: miso,
                version: [miso; 4]
            })
        );
        for cmd in f.borrow().cmds() {
            assert_eq!(cmd, [0x01, 0x01], "write during probe");
        }
        // Nothing else may talk to it afterwards.
        f.borrow_mut().log.clear();
        assert_eq!(block_on(d.init(&HW)), Err(Error::NotProbed));
        assert_eq!(block_on(d.configure(&modem())), Err(Error::NotProbed));
        assert_eq!(block_on(d.standby()), Err(Error::NotProbed));
        assert_eq!(block_on(d.take_irq()), Err(Error::NotProbed));
        assert_eq!(block_on(d.irq_status()), Err(Error::NotProbed));
        assert_eq!(block_on(d.clear_irq(Irq::all())), Err(Error::NotProbed));
        assert_eq!(block_on(d.rssi_inst()), Err(Error::NotProbed));
        assert_eq!(block_on(d.errors()), Err(Error::NotProbed));
        assert_eq!(block_on(d.sleep()), Err(Error::NotProbed));
        assert_eq!(block_on(d.recalibrate()), Err(Error::NotProbed));
        assert_eq!(block_on(d.start_tx(&[1])), Err(Error::NotProbed));
        assert!(f.borrow().log.is_empty());
    }
}

#[test]
fn probe_detects_bootloader() {
    // The bootloader answers GetVersion with type 0xDF.
    let f = Fake::lr1110();
    {
        let mut fk = f.borrow_mut();
        fk.version = [0x22, 0xDF, 0x01, 0x02];
        fk.from_flash = false;
    }
    assert_eq!(
        block_on(dut(&f).probe()),
        Err(Error::Bootloader {
            version: [0x22, 0xDF, 0x01, 0x02]
        })
    );
    // Stat2 bit 0 clear alone is enough.
    let f = Fake::lr1110();
    f.borrow_mut().from_flash = false;
    assert_eq!(
        block_on(dut(&f).probe()),
        Err(Error::Bootloader {
            version: [0x22, 0x01, 0x03, 0x07]
        })
    );
}

#[test]
fn probe_rejects_other_family_members_and_accepts_old_firmware() {
    let f = Fake::lr1110();
    f.borrow_mut().version = [0x22, 0x02, 0x01, 0x01];
    assert_eq!(
        block_on(dut(&f).probe()),
        Err(Error::NotFound {
            stat1: 0x06,
            version: [0x22, 0x02, 0x01, 0x01]
        })
    );
    // Firmware too old for the sync word is reported, not refused.
    let f = Fake::lr1110();
    f.borrow_mut().version = [0x22, 0x01, 0x03, 0x02];
    assert_eq!(block_on(dut(&f).probe()).unwrap().version, 0x0302);
}

#[test]
fn busy_stuck_times_out() {
    let f = Fake::lr1110();
    f.borrow_mut().busy_stuck = true;
    let mut d = dut(&f);
    assert_eq!(block_on(d.probe()), Err(Error::BusyTimeout));
    assert!(f.borrow().log.is_empty());
}

// --- init --------------------------------------------------------------

/// The init sequence for [`BOARD`] and [`HW`] on firmware 0x0307.
fn init_frames() -> Vec<Frame> {
    std::vec![
        // GetStatus as a command: the cause of the reset is cleared.
        c(&[0x01, 0x00]),
        Frame::Status,
        c(&[0x01, 0x0D]),
        c(&[0x01, 0x0E]),
        // TCXO 1.6 V, 5 ms = 164 RTC steps.
        c(&[0x01, 0x17, 0x00, 0x00, 0x00, 0xA4]),
        c(&[0x01, 0x10, 0x01]),
        c(&[0x01, 0x12, 0x0F, 0x00, 0x09, 0x0B, 0x0A, 0x00, 0x04, 0x00]),
        c(&[0x01, 0x2A, 0x01]),
        c(&[0x01, 0x0F, 0x3F]),
        c(&[0x02, 0x13, 0x01]),
        c(&[0x02, 0x0E, 0x02]),
        c(&[0x01, 0x0D]),
        c(&[0x01, 0x0E]),
        c(&CLEAR_ALL),
    ]
}

#[test]
fn init_sequence() {
    let f = Fake::lr1110();
    f.borrow_mut().calib_errors = 1 << 4;
    let mut d = probed(&f);
    block_on(d.init(&HW)).unwrap();
    assert_eq!(seq(&f), init_frames());
    // No second reset.
    assert_eq!(f.borrow().reset_log, [false, true]);
    // The errors the calibration raised, not the ones latched at reset.
    assert_eq!(d.last_errors(), 1 << 4);
    let fk = f.borrow();
    assert_eq!(fk.irq, 0);
    assert_eq!(fk.errors, 0);
    assert_eq!(fk.count(SET_RX_BOOSTED), 0, "boost before a frequency");
}

#[test]
fn init_skips_dio_drive_on_old_firmware() {
    let f = Fake::lr1110();
    f.borrow_mut().version = [0x22, 0x01, 0x03, 0x05];
    let mut d = probed(&f);
    block_on(d.init(&HW)).unwrap();
    assert_eq!(f.borrow().count(DRIVE_DIO_IN_SLEEP_MODE), 0);
    let mut want = init_frames();
    want.remove(7);
    assert_eq!(seq(&f), want);
    // 0x0306 is the first firmware that has it.
    let f = Fake::lr1110();
    f.borrow_mut().version = [0x22, 0x01, 0x03, 0x06];
    let mut d = probed(&f);
    block_on(d.init(&HW)).unwrap();
    assert_eq!(f.borrow().count(DRIVE_DIO_IN_SLEEP_MODE), 1);
}

#[test]
fn init_without_tcxo_on_ldo() {
    let f = Fake::lr1110();
    let mut d = probed(&f);
    let hw = LoraHwCaps {
        tcxo: None,
        regulator_dcdc: false,
        pa_mode: crate::types::PaMode::Table,
        ..HW
    };
    block_on(d.init(&hw)).unwrap();
    assert_eq!(f.borrow().count(SET_TCXO_MODE), 0);
    assert!(seq(&f).contains(&c(&[0x01, 0x10, 0x00])));
}

#[test]
fn init_rejections_send_nothing() {
    let f = Fake::lr1110();
    let mut d = dut(&f);
    assert_eq!(block_on(d.init(&HW)), Err(Error::NotProbed));
    let mut d = probed(&f);
    let wrong = LoraHwCaps {
        chip: LoraChipKind::Lr2021,
        ..HW
    };
    assert_eq!(
        block_on(d.init(&wrong)),
        Err(Error::WrongChip(LoraChipKind::Lr2021))
    );
    let pins = LoraHwCaps {
        rx_tx_enable_pins: true,
        ..HW
    };
    assert_eq!(
        block_on(d.init(&pins)),
        Err(Error::InvalidConfig(ConfigError::RxTxEnablePins))
    );
    assert!(f.borrow().log.is_empty());
    assert_eq!(block_on(d.configure(&modem())), Err(Error::NotInitialized));
    assert_eq!(
        block_on(d.start_rx_continuous()),
        Err(Error::NotInitialized)
    );
}

// --- configure -----------------------------------------------------------

#[test]
fn configure_sequence() {
    let f = Fake::lr1110();
    let mut d = initialised(&f);
    assert_eq!(d.caps().cad_base_peak, 0);
    block_on(d.configure(&modem())).unwrap();
    let mut want = std::vec![c(&STANDBY), c(&[0x01, 0x11, 0xD8, 0xDA])];
    want.extend(rx_programme());
    want.push(Frame::Status);
    assert_eq!(seq(&f), want);
    assert_eq!(d.mode, Mode::Standby);
    // No boost yet: it waits for the RX entry.
    assert_eq!(f.borrow().count(SET_RX_BOOSTED), 0);
}

#[test]
fn configure_refusals_send_nothing_and_keep_the_previous_config() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    let base = d.caps().cad_base_peak;
    let m = modem();
    let bad = [
        (ModemConfig { bw_hz: 7_812, ..m }, ConfigError::Bandwidth),
        (
            ModemConfig {
                bw_hz: 203_000,
                ..m
            },
            ConfigError::Bandwidth,
        ),
        (
            ModemConfig {
                freq_hz: 961_000_000,
                ..m
            },
            ConfigError::Frequency,
        ),
        (
            ModemConfig {
                freq_hz: 149_999_999,
                ..m
            },
            ConfigError::Frequency,
        ),
        (
            ModemConfig {
                freq_hz: 2_440_000_000,
                ..m
            },
            ConfigError::Frequency,
        ),
        (
            ModemConfig {
                tx_power_dbm: 23,
                ..m
            },
            ConfigError::TxPower,
        ),
        (
            ModemConfig {
                tx_power_dbm: -10,
                ..m
            },
            ConfigError::TxPower,
        ),
        (ModemConfig { sf: 4, ..m }, ConfigError::SpreadingFactor),
        (ModemConfig { sf: 13, ..m }, ConfigError::SpreadingFactor),
        (ModemConfig { cr: 4, ..m }, ConfigError::CodingRate),
        (ModemConfig { cr: 9, ..m }, ConfigError::CodingRate),
        (
            ModemConfig {
                preamble_len: 0,
                ..m
            },
            ConfigError::Preamble,
        ),
    ];
    for (cfg, err) in bad {
        assert_eq!(
            block_on(d.configure(&cfg)),
            Err(Error::InvalidConfig(err)),
            "{cfg:?}"
        );
    }
    assert!(f.borrow().log.is_empty());
    assert_eq!(d.cfg, Some(m));
    assert_eq!(d.caps().cad_base_peak, base);
    // The edges themselves are accepted.
    for cfg in [
        ModemConfig {
            freq_hz: 150_000_000,
            tx_power_dbm: -9,
            ..m
        },
        ModemConfig {
            freq_hz: 960_000_000,
            bw_hz: 10_417,
            sf: 12,
            cr: 8,
            ..m
        },
    ] {
        block_on(d.configure(&cfg)).unwrap();
    }
}

#[test]
fn configure_respects_board_power_cap() {
    let f = Fake::lr1110();
    let mut d = probed(&f);
    let hw = LoraHwCaps {
        max_power_dbm: 20,
        ..HW
    };
    block_on(d.init(&hw)).unwrap();
    f.borrow_mut().log.clear();
    let over = ModemConfig {
        tx_power_dbm: 21,
        ..modem()
    };
    assert_eq!(
        block_on(d.configure(&over)),
        Err(Error::InvalidConfig(ConfigError::TxPower))
    );
    assert!(f.borrow().log.is_empty());
    block_on(d.configure(&ModemConfig {
        tx_power_dbm: 20,
        ..modem()
    }))
    .unwrap();
}

/// The driver does not reset the chip by itself: the service does, and counts it.
#[test]
fn busy_stuck_in_configure_asks_for_a_restart() {
    let f = Fake::lr1110();
    let mut d = initialised(&f);
    let pulses = f.borrow().reset_log.len();
    f.borrow_mut().busy_stuck = true;
    let e = block_on(d.configure(&modem())).unwrap_err();
    assert_eq!(e, Error::BusyTimeout);
    assert_eq!(<Dut as LoRaChip>::error_health(&e), ChipHealth::NoAnswer);
    assert_eq!(f.borrow().reset_log.len(), pulses);
    assert_eq!(block_on(d.start_rx_continuous()), Err(Error::NotConfigured));
}

// --- RX ------------------------------------------------------------------

#[test]
fn start_rx_sequence_and_boost_once() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    let mut want = std::vec![c(&CLEAR_ALL)];
    want.extend(rx_programme());
    want.extend([c(&[0x02, 0x27, 0x01]), Frame::Status]);
    want.extend(rx_entry());
    assert_eq!(seq(&f), want);
    assert_eq!(d.mode, Mode::Rx);
    // The CMD_ERROR SetRxBoosted raises is cleared before RX.
    assert_eq!(f.borrow().irq, 0);

    // Again from RX: standby first, no second SetRxBoosted.
    f.borrow_mut().log.clear();
    block_on(d.start_rx_continuous()).unwrap();
    let mut want = std::vec![c(&STANDBY), c(&CLEAR_ALL)];
    want.extend(rx_programme());
    want.extend(rx_entry());
    assert_eq!(seq(&f), want);
}

#[test]
fn rx_entry_is_retried_once_when_the_chip_is_not_in_rx() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    f.borrow_mut().rx_entry_fails = 1;
    block_on(d.start_rx_continuous()).unwrap();
    let mut want = std::vec![c(&CLEAR_ALL)];
    want.extend(rx_programme());
    want.extend([c(&[0x02, 0x27, 0x01]), Frame::Status]);
    want.extend(rx_entry());
    want.push(c(&STANDBY));
    want.extend(rx_programme());
    want.extend([c(&CLEAR_ALL), c(&ACP), c(&SET_RX_CONT), Frame::Status]);
    assert_eq!(seq(&f), want);
    assert_eq!(f.borrow().mode, 4);
}

#[test]
fn rx_entry_that_fails_twice_is_an_error() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    f.borrow_mut().rx_entry_fails = 2;
    assert_eq!(block_on(d.start_rx_continuous()), Err(Error::NotReceiving));
    assert_ne!(d.mode, Mode::Rx);
    assert_eq!(f.borrow().count(SET_RX), 2);
}

#[test]
fn an_error_word_read_that_is_not_data_is_refused_and_not_cleared() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    f.borrow_mut().errors = 0x0008;
    f.borrow_mut().stale_op = Some(GET_ERRORS);
    raise(&f, IRQ_ERROR);
    f.borrow_mut().log.clear();
    assert!(matches!(
        block_on(d.take_irq()),
        Err(Error::BadResponse { .. })
    ));
    assert_eq!(d.last_errors(), 0);
    assert_eq!(f.borrow().count(CLEAR_ERRORS), 0);
    assert_eq!(f.borrow().errors, 0x0008);

    // The same in the init sequence: the latched word stays.
    let f = Fake::lr1110();
    let mut d = probed(&f);
    f.borrow_mut().stale_op = Some(GET_ERRORS);
    let hw = HW;
    assert!(matches!(
        block_on(d.init(&hw)),
        Err(Error::BadResponse { .. })
    ));
    assert_eq!(f.borrow().count(CLEAR_ERRORS), 0);
}

#[test]
fn an_rssi_read_that_is_not_data_is_refused() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    f.borrow_mut().rssi = 0x50;
    assert!(block_on(d.rssi_inst()).is_ok());
    f.borrow_mut().stale_op = Some(GET_RSSI_INST);
    assert!(matches!(
        block_on(d.rssi_inst()),
        Err(Error::BadResponse { .. })
    ));
}

#[test]
fn boost_follows_the_wanted_setting() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    // In RX: applied at once, then the spurious CMD_ERROR cleared.
    block_on(d.set_rx_boosted(false)).unwrap();
    let boost_off = c(&[0x02, 0x27, 0x00]);
    assert_eq!(seq(&f), [boost_off, Frame::Status, c(&CLEAR_ALL)]);
    assert_eq!(f.borrow().irq, 0);
    f.borrow_mut().log.clear();
    block_on(d.set_rx_boosted(false)).unwrap();
    assert!(seq(&f).is_empty());
    // Out of RX: nothing now, written at the next RX entry.
    block_on(d.standby()).unwrap();
    f.borrow_mut().log.clear();
    block_on(d.set_rx_boosted(true)).unwrap();
    assert!(seq(&f).is_empty());
    block_on(d.start_rx_continuous()).unwrap();
    assert!(seq(&f).contains(&c(&[0x02, 0x27, 0x01])));
}

/// A change that no chip answered to is not taken for done, also if it only looks so.
#[test]
fn a_boost_the_chip_did_not_hear_is_written_again_at_the_next_rx_entry() {
    for miso in [0x00, 0xFF] {
        let f = Fake::lr1110();
        let mut d = receiving(&f);
        f.borrow_mut().absent = Some(miso);
        assert_eq!(block_on(d.set_rx_boosted(false)), Err(Error::BusFault));
        f.borrow_mut().absent = None;
        f.borrow_mut().log.clear();
        block_on(d.start_rx_continuous()).unwrap();
        assert!(seq(&f).contains(&c(&[0x02, 0x27, 0x00])));
        f.borrow_mut().log.clear();
        block_on(d.start_rx_continuous()).unwrap();
        assert_eq!(f.borrow().count(SET_RX_BOOSTED), 0);
    }
}

#[test]
fn a_bus_without_an_answer_counts_as_no_answer() {
    for e in [
        Error::BusyTimeout,
        Error::BusFault,
        Error::BadResponse { stat1: 0xFF },
    ] {
        assert_eq!(<Dut as LoRaChip>::error_health(&e), ChipHealth::NoAnswer);
    }
    assert_eq!(
        <Dut as LoRaChip>::error_health(&Error::CadTimeout),
        ChipHealth::Good
    );
}

#[test]
fn read_rx_delivers_a_frame() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    {
        let mut fk = f.borrow_mut();
        fk.rx_len = 5;
        fk.rx_start = 0x10;
        fk.mode = 1;
    }
    raise(
        &f,
        IRQ_RX_DONE | IRQ_SYNC_WORD_HEADER_VALID | IRQ_PREAMBLE_DETECTED,
    );
    block_on(d.wait_dio1()).unwrap();
    let irq = block_on(d.take_irq()).unwrap();
    assert_eq!(
        irq,
        Irq::RX_DONE | Irq::HEADER_VALID | Irq::PREAMBLE_DETECTED
    );
    assert_eq!(seq(&f), [Frame::Status, c(&CLEAR_ALL)]);
    f.borrow_mut().log.clear();

    let mut buf = [0u8; 255];
    let meta = block_on(d.read_rx(&mut buf)).unwrap();
    assert_eq!(
        meta,
        RxMeta {
            len: 5,
            snr_q4: -10,
            rssi_dbm: -40
        }
    );
    assert_eq!(&buf[..5], &[0x10, 0x11, 0x12, 0x13, 0x14]);
    let mut want = std::vec![
        c(&[0x02, 0x30]),
        c(&[0x02, 0x03]),
        c(&[0x02, 0x04]),
        c(&[0x01, 0x0A, 0x10, 0x05]),
        c(&CLEAR_RX_BUF),
    ];
    want.extend(rx_entry());
    assert_eq!(seq(&f), want);
    assert_eq!(d.mode, Mode::Rx);
    // The frame is consumed.
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::NoFrame));
    assert!(seq(&f).is_empty());
}

#[test]
fn read_rx_full_length_frame_at_buffer_end() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    {
        let mut fk = f.borrow_mut();
        fk.rx_len = 255;
        fk.rx_start = 1;
    }
    raise(&f, IRQ_RX_DONE);
    block_on(d.take_irq()).unwrap();
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)).unwrap().len, 255);
    assert_eq!(buf[254], 255);
}

#[test]
fn read_rx_bounds_checks_length_and_offset() {
    // (length, start, stale buffer-status answer)
    for (len, start, stale) in [
        (0u8, 0u8, false),
        (5, 0xFC, false),
        (255, 2, false),
        (5, 0, true),
    ] {
        let f = Fake::lr1110();
        let mut d = receiving(&f);
        {
            let mut fk = f.borrow_mut();
            fk.rx_len = len;
            fk.rx_start = start;
            if stale {
                fk.stale_op = Some(GET_RX_BUFFER_STATUS);
            }
        }
        raise(&f, IRQ_RX_DONE);
        block_on(d.take_irq()).unwrap();
        f.borrow_mut().log.clear();
        let mut buf = [0u8; 255];
        let err = block_on(d.read_rx(&mut buf)).unwrap_err();
        assert!(
            matches!(err, Error::InvalidFrameLength(_)),
            "len {len} start {start}: {err:?}"
        );
        let fk = f.borrow();
        assert_eq!(fk.count(READ_BUFFER8), 0, "read on an unchecked length");
        assert_eq!(fk.count(CLEAR_RX_BUFFER), 1);
        assert_eq!(fk.mode, 4, "back in RX");
    }
}

#[test]
fn read_rx_rejects_header_without_crc_and_crc_errors() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    f.borrow_mut().header_info = 0x01;
    f.borrow_mut().rx_len = 5;
    raise(&f, IRQ_RX_DONE);
    block_on(d.take_irq()).unwrap();
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::HeaderWithoutCrc));
    assert_eq!(f.borrow().count(GET_RX_BUFFER_STATUS), 0);
    assert_eq!(f.borrow().count(CLEAR_RX_BUFFER), 1);

    let f = Fake::lr1110();
    let mut d = receiving(&f);
    raise(&f, IRQ_RX_DONE | IRQ_CRC_ERROR | IRQ_SYNC_WORD_HEADER_VALID);
    block_on(d.take_irq()).unwrap();
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::Crc));
    let mut want = std::vec![c(&CLEAR_RX_BUF)];
    want.extend(rx_entry());
    assert_eq!(seq(&f), want);
}

#[test]
fn reception_errors_without_rx_done_recover_in_take_irq() {
    // Header error: standby (the buffer start drifts until one), clear, RX.
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    raise(&f, IRQ_HEADER_ERROR | IRQ_PREAMBLE_DETECTED);
    assert_eq!(
        block_on(d.take_irq()).unwrap(),
        Irq::HEADER_ERR | Irq::PREAMBLE_DETECTED
    );
    let mut want = std::vec![Frame::Status, c(&CLEAR_ALL), c(&STANDBY), c(&CLEAR_RX_BUF)];
    want.extend(rx_entry());
    assert_eq!(seq(&f), want);
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::NoFrame));

    // CRC error alone: the chip fell back already, no standby.
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    raise(&f, IRQ_CRC_ERROR);
    assert_eq!(block_on(d.take_irq()).unwrap(), Irq::CRC_ERR);
    let mut want = std::vec![Frame::Status, c(&CLEAR_ALL), c(&CLEAR_RX_BUF)];
    want.extend(rx_entry());
    assert_eq!(seq(&f), want);

    // Outside RX nothing is recovered.
    let f = Fake::lr1110();
    let mut d = ready(&f);
    raise(&f, IRQ_CRC_ERROR);
    block_on(d.take_irq()).unwrap();
    assert_eq!(seq(&f), [Frame::Status, c(&CLEAR_ALL)]);
}

#[test]
fn header_error_over_a_valid_header_is_suppressed() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    raise(&f, IRQ_HEADER_ERROR | IRQ_SYNC_WORD_HEADER_VALID);
    assert_eq!(block_on(d.take_irq()).unwrap(), Irq::HEADER_VALID);
    assert_eq!(seq(&f), [Frame::Status, c(&CLEAR_ALL)]);

    // The frame it rode on is delivered; the raw header error still costs a
    // standby before the buffer is cleared (errata).
    f.borrow_mut().rx_len = 3;
    raise(
        &f,
        IRQ_RX_DONE | IRQ_HEADER_ERROR | IRQ_SYNC_WORD_HEADER_VALID,
    );
    assert_eq!(
        block_on(d.take_irq()).unwrap(),
        Irq::RX_DONE | Irq::HEADER_VALID
    );
    f.borrow_mut().log.clear();
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)).unwrap().len, 3);
    let log = seq(&f);
    let i = log.iter().position(|fr| *fr == c(&STANDBY)).unwrap();
    assert_eq!(log[i + 1], c(&CLEAR_RX_BUF));
}

#[test]
fn every_irq_bit_maps() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    for (bit, irq) in [
        (IRQ_TX_DONE, Irq::TX_DONE),
        (IRQ_RX_DONE, Irq::RX_DONE),
        (IRQ_PREAMBLE_DETECTED, Irq::PREAMBLE_DETECTED),
        (IRQ_SYNC_WORD_HEADER_VALID, Irq::HEADER_VALID),
        (IRQ_HEADER_ERROR, Irq::HEADER_ERR),
        (IRQ_CRC_ERROR, Irq::CRC_ERR),
        (IRQ_CAD_DONE, Irq::CAD_DONE),
        (IRQ_CAD_DETECTED, Irq::CAD_DETECTED),
        (IRQ_TIMEOUT, Irq::TIMEOUT),
        (IRQ_CMD_ERROR, Irq::empty()),
    ] {
        raise(&f, bit);
        assert_eq!(block_on(d.irq_status()).unwrap(), irq);
        assert_eq!(block_on(d.take_irq()).unwrap(), irq);
        assert_eq!(f.borrow().irq, 0);
    }
}

#[test]
fn irq_error_reads_and_clears_the_error_word() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    f.borrow_mut().errors = 0x0008;
    raise(&f, IRQ_ERROR | IRQ_CMD_ERROR);
    assert_eq!(block_on(d.take_irq()).unwrap(), Irq::empty());
    assert_eq!(d.last_errors(), 0x0008);
    assert_eq!(
        seq(&f),
        [
            Frame::Status,
            c(&CLEAR_ALL),
            c(&[0x01, 0x0D]),
            c(&[0x01, 0x0E])
        ]
    );
    assert_eq!(f.borrow().errors, 0);
}

#[test]
fn irq_status_and_clear_irq() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    raise(&f, IRQ_PREAMBLE_DETECTED | IRQ_SYNC_WORD_HEADER_VALID);
    assert_eq!(
        block_on(d.irq_status()).unwrap(),
        Irq::PREAMBLE_DETECTED | Irq::HEADER_VALID
    );
    assert_eq!(seq(&f), [Frame::Status]);
    f.borrow_mut().log.clear();
    // A partial clear carries CMD_ERROR, or the chip would raise it.
    block_on(d.clear_irq(Irq::HEADER_VALID)).unwrap();
    assert_eq!(seq(&f), [c(&[0x01, 0x14, 0x00, 0x40, 0x00, 0x20])]);
    assert_eq!(f.borrow().irq, IRQ_PREAMBLE_DETECTED);
    f.borrow_mut().log.clear();
    block_on(d.clear_irq(Irq::empty())).unwrap();
    assert!(seq(&f).is_empty());
}

// --- TX ------------------------------------------------------------------

#[test]
fn start_tx_sequence() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    block_on(d.start_tx(&[1, 2, 3])).unwrap();
    assert_eq!(
        seq(&f),
        [
            c(&STANDBY),
            c(&[0x02, 0x0B, 0x33, 0xD5, 0x51, 0x50]),
            c(&[0x02, 0x0F, 0x08, 0x03, 0x01, 0x00]),
            c(&[0x02, 0x10, 0x00, 0x10, 0x00, 0xFF, 0x01, 0x00]),
            c(&[0x02, 0x2B, 0x12]),
            c(&[0x02, 0x15, 0x01, 0x01, 0x04, 0x07]),
            c(&[0x02, 0x11, 0x16, 0x02]),
            c(&[0x01, 0x13, 0x00, 0x00, 0x07, 0xEC, 0x00, 0x00, 0x00, 0x00]),
            c(&[0x02, 0x10, 0x00, 0x10, 0x00, 0x03, 0x01, 0x00]),
            c(&[0x01, 0x09, 1, 2, 3]),
            c(&CLEAR_ALL),
            c(&ACP),
            Frame::Status,
            // 10 s floor = 0x050000 RTC steps.
            c(&[0x02, 0x0A, 0x05, 0x00, 0x00]),
        ]
    );
    assert_eq!(f.borrow().tx_buf, [1, 2, 3]);
    assert_eq!(d.mode, Mode::Tx);
    raise(&f, IRQ_TX_DONE);
    assert_eq!(block_on(d.take_irq()).unwrap(), Irq::TX_DONE);
    assert_eq!(d.mode, Mode::Standby);
}

#[test]
fn start_tx_power_floor_and_length_refusals() {
    let f = Fake::lr1110();
    let mut d = initialised(&f);
    block_on(d.configure(&ModemConfig {
        tx_power_dbm: -9,
        ..modem()
    }))
    .unwrap();
    block_on(d.start_tx(&[0xAA; 255])).unwrap();
    assert!(seq(&f).contains(&c(&[0x02, 0x11, 0xF7, 0x02])));
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.start_tx(&[])), Err(Error::InvalidLength(0)));
    assert_eq!(
        block_on(d.start_tx(&[0; 256])),
        Err(Error::InvalidLength(256))
    );
    assert!(seq(&f).is_empty());
}

// --- CAD -----------------------------------------------------------------

#[test]
fn cad_sequence_and_result() {
    for det in [true, false] {
        let f = Fake::lr1110();
        let mut d = receiving(&f);
        f.borrow_mut().cad_result = Some(det);
        let p = CadParams {
            det_peak: 44,
            det_min: 10,
            symbols: 4,
        };
        assert_eq!(block_on(d.cad(&p)), Ok(det));
        assert_eq!(
            seq(&f),
            [
                c(&STANDBY),
                c(&[0x02, 0x0D, 0x04, 0x2C, 0x0A, 0x00, 0x00, 0x00, 0x00]),
                c(&CLEAR_ALL),
                c(&ACP),
                Frame::Status,
                c(&[0x02, 0x18]),
                Frame::Status,
                c(&CLEAR_ALL),
            ]
        );
        assert_eq!(d.mode, Mode::Standby);
    }
}

#[test]
fn cad_defaults_and_refusals() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    f.borrow_mut().cad_result = Some(false);
    let p = CadParams {
        det_peak: 0,
        det_min: 0,
        symbols: 4,
    };
    block_on(d.cad(&p)).unwrap();
    // SF8 below 125 kHz, 4 symbols: 51 - 1.
    assert!(seq(&f).contains(&c(&[0x02, 0x0D, 0x04, 50, 10, 0x00, 0x00, 0x00, 0x00])));
    assert_eq!(d.caps().cad_base_peak, 50);
    f.borrow_mut().log.clear();
    for symbols in [0u8, 3, 32] {
        assert_eq!(
            block_on(d.cad(&CadParams { symbols, ..p })),
            Err(Error::InvalidConfig(ConfigError::CadSymbols))
        );
    }
    assert!(seq(&f).is_empty());
}

#[test]
fn cad_timeout_returns_to_standby() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    let p = CadParams {
        det_peak: 0,
        det_min: 0,
        symbols: 4,
    };
    assert_eq!(block_on(d.cad(&p)), Err(Error::CadTimeout));
    assert_eq!(seq(&f).last(), Some(&c(&STANDBY)));
    assert_eq!(d.mode, Mode::Standby);
}

#[test]
fn cad_probe_arms_a_single_rx_on_detection() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    f.borrow_mut().cad_result = Some(true);
    let p = CadParams {
        det_peak: 50,
        det_min: 10,
        symbols: 4,
    };
    assert_eq!(block_on(d.cad_probe(&p, 1000)), Ok(CadProbe::Busy));
    let log = seq(&f);
    assert_eq!(
        &log[log.len() - 4..],
        [
            c(&[0x02, 0x10, 0x00, 0x10, 0x00, 0xFF, 0x01, 0x00]),
            c(&CLEAR_ALL),
            c(&ACP),
            // 1000 ms = 32 768 steps.
            c(&[0x02, 0x09, 0x00, 0x80, 0x00]),
        ]
    );
    assert_eq!(d.mode, Mode::Rx);
    // Its timeout ends the RX.
    raise(&f, IRQ_TIMEOUT);
    assert_eq!(block_on(d.take_irq()).unwrap(), Irq::TIMEOUT);
    assert_eq!(d.mode, Mode::Standby);

    // A zero timeout is not a no-timeout single RX.
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    f.borrow_mut().cad_result = Some(true);
    block_on(d.cad_probe(&p, 0)).unwrap();
    assert_eq!(seq(&f).last(), Some(&c(&[0x02, 0x09, 0x00, 0x00, 0x01])));

    let f = Fake::lr1110();
    let mut d = receiving(&f);
    f.borrow_mut().cad_result = Some(false);
    assert_eq!(block_on(d.cad_probe(&p, 1000)), Ok(CadProbe::Free));
    assert_eq!(f.borrow().count(SET_RX), 0);
    assert_eq!(d.mode, Mode::Standby);
    // Chip-side CAD-then-TX is not offered.
    assert_eq!(
        block_on(d.cad_then_tx(&p, &[1])),
        Ok(crate::types::CadTx::Unsupported)
    );
}

#[test]
fn acp_precedes_every_rx_tx_and_cad() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    f.borrow_mut().rx_entry_fails = 1;
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().cad_result = Some(true);
    let p = CadParams {
        det_peak: 0,
        det_min: 0,
        symbols: 4,
    };
    block_on(d.cad_probe(&p, 500)).unwrap();
    f.borrow_mut().rx_len = 4;
    raise(&f, IRQ_RX_DONE);
    block_on(d.take_irq()).unwrap();
    block_on(d.read_rx(&mut [0; 255])).unwrap();
    block_on(d.start_tx(&[9; 20])).unwrap();
    raise(&f, IRQ_TX_DONE);
    block_on(d.take_irq()).unwrap();
    block_on(d.start_rx_continuous()).unwrap();
    let cmds = f.borrow().cmds();
    let mut n = 0;
    for (i, cmd) in cmds.iter().enumerate() {
        if matches!(op_of(cmd), SET_RX | SET_TX | SET_CAD) {
            assert_eq!(cmds[i - 1], ACP, "no ACP before {cmd:02x?}");
            n += 1;
        }
    }
    assert_eq!(n, f.borrow().count(WRITE_REGMEM32_MASK));
    assert!(n >= 7);
}

// --- misc ----------------------------------------------------------------

#[test]
fn rssi_and_errors() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    f.borrow_mut().rssi = 0xC8;
    assert_eq!(block_on(d.rssi_inst()), Ok(-100));
    assert_eq!(seq(&f), [c(&[0x02, 0x05])]);
    f.borrow_mut().log.clear();
    f.borrow_mut().errors = 0x0021;
    assert_eq!(block_on(d.errors()), Ok(0x0021));
    assert_eq!(d.last_errors(), 0x0021);
    assert_eq!(seq(&f), [c(&[0x01, 0x0D]), c(&[0x01, 0x0E])]);
    assert_eq!(f.borrow().errors, 0);
}

#[test]
fn sleep_is_cold_and_holds_the_chip_in_reset() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    block_on(d.sleep()).unwrap();
    assert_eq!(seq(&f), [c(&[0x01, 0x1B, 0x00, 0x00, 0x00, 0x00, 0x00])]);
    assert_eq!(f.borrow().reset_log.last(), Some(&false));
    assert_eq!(block_on(d.start_rx_continuous()), Err(Error::NotProbed));
    assert_eq!(block_on(d.start_tx(&[1])), Err(Error::NotProbed));
    assert_eq!(d.caps().cad_base_peak, 0);
    block_on(d.probe()).unwrap();
    assert_eq!(f.borrow().reset_log.last(), Some(&true));
    assert_eq!(
        block_on(d.start_rx_continuous()),
        Err(Error::NotInitialized)
    );
    // Reset since `init`: it sleeps all the same.
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    f.borrow_mut().cause = RESET_ANALOG;
    assert_eq!(block_on(d.sleep()), Ok(()));
}

#[test]
fn recalibrate_sequence() {
    let f = Fake::lr1110();
    let mut d = initialised(&f);
    assert_eq!(block_on(d.recalibrate()), Err(Error::NotConfigured));
    block_on(d.configure(&modem())).unwrap();
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().log.clear();
    block_on(d.recalibrate()).unwrap();
    assert_eq!(
        seq(&f),
        [
            c(&[0x01, 0x1B, 0x01, 0x00, 0x00, 0x00, 0x00]),
            Frame::Wake,
            c(&STANDBY),
            c(&[0x01, 0x0F, 0x3F]),
            c(&[0x01, 0x11, 0xD8, 0xDB]),
            c(&[0x02, 0x27, 0x01]),
            Frame::Status,
            c(&CLEAR_ALL),
        ]
    );
    assert_eq!(d.mode, Mode::Standby);
    assert_eq!(f.borrow().irq, 0);
}

#[test]
fn caps() {
    let f = Fake::lr1110();
    let d = ready(&f);
    assert_eq!(
        d.caps(),
        ChipCaps {
            needs_agc_reset: false,
            image_cal_on_temp: true,
            cad_base_peak: 50,
            cad_peak_min: 40,
            cad_peak_max: 100,
            dc_wake_us: 0,
        }
    );
    assert_eq!([4, 8, 16].map(|n| d.cad_base_peak(n)), [50, 49, 49]);
    assert_eq!(cad_det_peak(7, 62_500, 4), 44);
}

#[test]
fn release_returns_the_parts() {
    let f = Fake::lr1110();
    let d = dut(&f);
    let (_spi, _pins, _delay) = d.release();
    assert!(f.borrow().log.is_empty());
}

// --- status hardening ----------------------------------------------------

#[test]
fn stale_header_infos_or_packet_status_is_not_trusted() {
    for (op, want) in [
        (GET_LORA_RX_HEADER_INFOS, Error::InvalidFrameLength(0)),
        (GET_PACKET_STATUS, Error::InvalidFrameLength(5)),
    ] {
        let f = Fake::lr1110();
        let mut d = receiving(&f);
        {
            let mut fk = f.borrow_mut();
            fk.rx_len = 5;
            fk.stale_op = Some(op);
        }
        raise(&f, IRQ_RX_DONE);
        block_on(d.take_irq()).unwrap();
        f.borrow_mut().log.clear();
        let mut buf = [0u8; 255];
        assert_eq!(block_on(d.read_rx(&mut buf)), Err(want));
        let fk = f.borrow();
        assert_eq!(fk.count(READ_BUFFER8), 0);
        assert_eq!(fk.count(CLEAR_RX_BUFFER), 1);
        assert_eq!(fk.mode, 4, "back in RX");
    }
}

#[test]
fn all_ones_status_is_a_bus_fault_not_an_irq() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    f.borrow_mut().status_ones = true;
    assert_eq!(block_on(d.take_irq()), Err(Error::BusFault));
    assert_eq!(block_on(d.irq_status()), Err(Error::BusFault));
    // No frame was announced, and the chip is not asked to read one.
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::NoFrame));
    // The bus coming back clears the fault.
    f.borrow_mut().status_ones = false;
    assert_eq!(block_on(d.take_irq()).unwrap(), Irq::empty());
}

#[test]
fn probe_with_floating_status_read_is_not_found_or_a_bus_fault() {
    // Version answers are fine, only the status read floats: an error, no panic.
    let f = Fake::lr1110();
    f.borrow_mut().status_ones = true;
    assert_eq!(block_on(dut(&f).probe()), Err(Error::BusFault));
    assert_eq!(f.borrow().reset_log.len(), 6, "three cycles");
}

/// By the cause of its last start, in any mode, and also when it receives again.
#[test]
fn check_sees_a_reset_chip_in_every_mode() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    for mode in 1..=5 {
        // 5 and 6 are wake-ups from sleep.
        for cause in 0..=6 {
            f.borrow_mut().mode = mode;
            f.borrow_mut().cause = cause;
            let want = if (1..=4).contains(&cause) {
                ChipHealth::Reset
            } else {
                ChipHealth::Good
            };
            assert_eq!(block_on(d.check()), Ok(want), "mode {mode}, cause {cause}");
        }
    }
}

/// No CAD and no transmit starts, and the error says why.
#[test]
fn a_reset_chip_is_never_told_to_transmit() {
    let p = CadParams {
        det_peak: 0,
        det_min: 0,
        symbols: 4,
    };
    for cad in [false, true] {
        let f = Fake::lr1110();
        let mut d = ready(&f);
        f.borrow_mut().cause = RESET_ANALOG;
        let e = if cad {
            block_on(d.cad(&p)).unwrap_err()
        } else {
            block_on(d.start_tx(&[1, 2, 3])).unwrap_err()
        };
        assert_eq!(e, Error::SettingsLost);
        assert_eq!(<Dut as LoRaChip>::error_health(&e), ChipHealth::Reset);
        assert_eq!(f.borrow().count(SET_TX) + f.borrow().count(SET_CAD), 0);
    }
}

/// Told while it takes the sleep command, because its wake names another cause.
#[test]
fn a_recalibration_finds_a_reset_chip() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    f.borrow_mut().cause = RESET_ANALOG;
    assert_eq!(block_on(d.recalibrate()), Err(Error::SettingsLost));
    assert_eq!(f.borrow().count(CALIBRATE), 0);
}

/// The driver then no longer says RX, and a chip in standby is no sound one.
#[test]
fn check_fails_after_an_rx_entry_that_did_not_take() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    f.borrow_mut().rx_entry_fails = 2;
    assert_eq!(block_on(d.start_rx_continuous()), Err(Error::NotReceiving));
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Reset));
}

#[test]
fn check_wants_the_chip_in_rx() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Good), "standby");
    let mut d = receiving(&f);
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Good));
    f.borrow_mut().mode = CHIP_MODE_STBY_RC;
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Reset));
    f.borrow_mut().mode = 0;
    assert_eq!(block_on(d.check()), Ok(ChipHealth::NoAnswer));
    // All ones: the driver's own bus fault, which the service counts as no answer.
    f.borrow_mut().status_ones = true;
    assert_eq!(block_on(d.check()), Err(Error::BusFault));
}

/// Semtech's driver is the only word for it that GetStatus clears the cause. Where it does not, the
/// chip must work without it: a reset is then seen by the mode alone.
#[test]
fn a_cause_that_does_not_clear_is_ignored_until_the_next_init() {
    let f = Fake::lr1110();
    f.borrow_mut().cause_sticks = true;
    let mut d = dut(&f);
    let lines = crate::test_log::count("does not clear", || {
        for _ in 0..2 {
            block_on(d.probe()).unwrap();
            block_on(d.init(&HW)).unwrap();
            assert_ne!(f.borrow().cause, 0);
            block_on(d.configure(&modem())).unwrap();
            block_on(d.start_rx_continuous()).unwrap();
            assert_eq!(block_on(d.check()), Ok(ChipHealth::Good));
            block_on(d.recalibrate()).unwrap();
            f.borrow_mut().cause = RESET_ANALOG;
            block_on(d.start_tx(&[1, 2, 3])).unwrap();
            assert_eq!(block_on(d.check()), Ok(ChipHealth::Good));
        }
    });
    assert_eq!(lines, 1, "said once, not at every restart");
    // The mode still tells.
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().mode = CHIP_MODE_STBY_RC;
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Reset));
    // A chip that clears it is believed again.
    f.borrow_mut().cause_sticks = false;
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    f.borrow_mut().cause = RESET_ANALOG;
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Reset));
}

/// It takes the settings and says that it receives, but runs without what `init` set.
#[test]
fn a_reset_chip_is_neither_configured_nor_receiving() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    f.borrow_mut().cause = RESET_ANALOG;
    let e = block_on(d.start_rx_continuous()).unwrap_err();
    assert_eq!(e, Error::SettingsLost);
    assert_eq!(<Dut as LoRaChip>::error_health(&e), ChipHealth::Reset);
    assert_eq!(block_on(d.configure(&modem())), Err(Error::SettingsLost));
    assert_eq!(block_on(d.start_rx_continuous()), Err(Error::NotConfigured));
}

/// A chip that hangs, or that a restart did not find, draws no power while the node is off.
#[test]
fn sleep_holds_a_dead_chip_in_reset() {
    let f = Fake::lr1110();
    let mut d = ready(&f);
    f.borrow_mut().busy_stuck = true;
    assert_eq!(block_on(LoRaChip::sleep(&mut d)), Err(Error::BusyTimeout));
    assert_eq!(f.borrow().reset_log.last(), Some(&false));

    let f = Fake::lr1110();
    let mut d = ready(&f);
    f.borrow_mut().absent = Some(0xFF);
    assert!(block_on(d.probe()).is_err());
    assert_eq!(f.borrow().reset_log.last(), Some(&true));
    assert_eq!(block_on(LoRaChip::sleep(&mut d)), Err(Error::NotProbed));
    assert_eq!(f.borrow().reset_log.last(), Some(&false));
}

/// The frame was read before, so it counts; the next check finds the reset.
#[test]
fn a_frame_read_right_before_a_reset_is_delivered() {
    let f = Fake::lr1110();
    let mut d = receiving(&f);
    f.borrow_mut().rx_len = 4;
    raise(&f, IRQ_RX_DONE);
    block_on(d.take_irq()).unwrap();
    f.borrow_mut().cause = RESET_ANALOG;
    assert_eq!(block_on(d.read_rx(&mut [0; 255])).unwrap().len, 4);
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Reset));
}

/// A glitch in the question whether the chip was reset is no reason to restart it. Two are.
#[test]
fn one_bad_status_read_fails_neither_a_setup_nor_a_transmit() {
    let f = Fake::lr1110();
    let mut d = probed(&f);
    f.borrow_mut().ones_left = 1;
    block_on(d.init(&HW)).unwrap();
    f.borrow_mut().ones_left = 1;
    block_on(d.configure(&modem())).unwrap();
    f.borrow_mut().ones_left = 1;
    block_on(d.start_tx(&[1, 2, 3])).unwrap();
    f.borrow_mut().ones_left = 2;
    assert_eq!(block_on(d.configure(&modem())), Err(Error::BusFault));
}

//! Driver tests against a command-level fake LR2021.
//!
//! The fake decodes every NSS window: command windows are logged byte for
//! byte, answer windows are served from the last read command, a bare
//! status window returns stat1/stat2/IRQ. It asserts the host clocks only
//! 0x00 while reading and never commands a sleeping chip.

extern crate std;

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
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
use crate::timing::preamble_len_for_sf;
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

#[derive(Default)]
struct Fake {
    log: Vec<Frame>,
    pending: Option<(u16, Vec<u8>)>,
    /// Upcoming answer windows that lose the BUSY race (stat CMD_OK).
    stale: usize,
    /// Every MISO byte reads this (chip absent).
    absent: Option<u8>,
    irq: u32,
    dio_mask: u32,
    errors: u16,
    xosc_fail_with_tcxo: bool,
    xosc_fail_always: bool,
    tcxo_set: bool,
    fe_errors: VecDeque<u16>,
    /// CalibFE commands to refuse (status CMD_FAIL), and the error bits they raise.
    fe_rejects: usize,
    fe_reject_word: u16,
    last_status: u8,
    mode: u8,
    reset_mode: u8,
    /// Stat2 bits 7:4: 2 after NRESET, until GetStatus is sent as a command.
    cause: u8,
    /// It stays all the same.
    cause_sticks: bool,
    /// Upcoming SetRx commands that do not take.
    rx_entry_fails: usize,
    version: [u8; 2],
    mem: HashMap<u32, u32>,
    pram_takes: bool,
    /// The supply dips when the patch is started.
    dip_in_patch: bool,
    rx_fifo: Vec<u8>,
    rx_fifo_clears: usize,
    rx_len: u16,
    pkt_status: [u8; 9],
    tx_fifo: Vec<u8>,
    rssi: u8,
    cad_result: Option<bool>,
    /// A stray, non-CAD_DONE IRQ raised by SET_LORA_CAD; the CAD answer then comes only after
    /// the first GET_AND_CLEAR_IRQ.
    cad_stray_first: bool,
    cad_later: Option<bool>,
    /// The first status read after SET_LORA_CAD has this in every byte.
    bad_cad_answer: Option<u8>,
    /// Raised together with CAD_DONE.
    cad_extra_irq: u32,
    /// From SET_LORA_CAD on every answer is zeros.
    cad_goes_silent: bool,
    busy_stuck: bool,
    sleeping: bool,
    reset_log: Vec<bool>,
}

type Shared = Rc<RefCell<Fake>>;

fn op_of(w: &[u8]) -> u16 {
    u16::from_be_bytes([w[0], w[1]])
}

impl Fake {
    fn lr2021() -> Shared {
        Rc::new(RefCell::new(Fake {
            version: [0x01, 0x18],
            mode: CHIP_MODE_STBY_RC,
            reset_mode: CHIP_MODE_STBY_RC,
            last_status: CMD_STATUS_OK,
            pram_takes: true,
            pkt_status: [0x11, 0, 0, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        }))
    }

    fn reset(&mut self) {
        self.mode = self.reset_mode;
        self.cause = RESET_PIN;
        self.tcxo_set = false;
        self.errors = 0;
        self.irq = 0;
        self.dio_mask = 0;
        self.mem.clear();
        self.sleeping = false;
        self.pending = None;
    }

    fn stat(&self, cmd_status: u8) -> [u8; 2] {
        [
            (cmd_status << 1) | u8::from(self.irq != 0),
            self.cause << 4 | self.mode,
        ]
    }

    fn apply(&mut self, w: &[u8]) {
        assert!(!self.sleeping, "command {w:02x?} to a sleeping chip");
        let op = op_of(w);
        let a = &w[2..];
        self.last_status = CMD_STATUS_OK;
        let read = |f: &mut Fake, data: Vec<u8>| {
            f.pending = Some((op, data));
            f.last_status = CMD_STATUS_DATA;
        };
        match op {
            GET_STATUS if !self.cause_sticks => self.cause = 0,
            GET_VERSION => read(self, self.version.to_vec()),
            GET_ERRORS => read(self, self.errors.to_be_bytes().to_vec()),
            CLEAR_ERRORS => self.errors = 0,
            SET_DIO_IRQ_CFG => self.dio_mask = u32::from_be_bytes([a[1], a[2], a[3], a[4]]),
            CLEAR_IRQ => self.irq &= !u32::from_be_bytes([a[0], a[1], a[2], a[3]]),
            GET_AND_CLEAR_IRQ => read(self, self.irq.to_be_bytes().to_vec()),
            CLEAR_RX_FIFO => self.rx_fifo_clears += 1,
            SET_TCXO_MODE => self.tcxo_set = true,
            CALIBRATE => {
                if self.xosc_fail_always || (self.tcxo_set && self.xosc_fail_with_tcxo) {
                    self.errors |= ERR_HF_XOSC_START;
                }
            }
            CALIBRATE_FRONT_END => {
                self.errors |= self.fe_errors.pop_front().unwrap_or(0);
                if self.fe_rejects > 0 {
                    self.fe_rejects -= 1;
                    self.errors |= self.fe_reject_word;
                    self.last_status = 0;
                }
            }
            SET_SLEEP => {
                self.sleeping = true;
                self.mode = 0;
            }
            SET_STANDBY => self.mode = CHIP_MODE_STBY_RC,
            ENABLE_PRAM if self.dip_in_patch => {
                self.reset();
                self.cause = RESET_POWER;
            }
            ENABLE_PRAM => {
                if self.pram_takes && self.mem.get(&PRAM_BASE) == Some(&PRAM_MAGIC) {
                    self.mem.insert(PRAM_MAGIC_ADDR, PRAM_MAGIC);
                    self.mem.insert(PRAM_TYPE_VERSION_ADDR, 0x0003_1304);
                }
            }
            WRITE_REGMEM32 => {
                let addr = u32::from_be_bytes([0, a[0], a[1], a[2]]);
                for (i, c) in a[3..].chunks(4).enumerate() {
                    let v = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
                    self.mem.insert(addr + 4 * i as u32, v);
                }
            }
            READ_REGMEM32 => {
                let addr = u32::from_be_bytes([0, a[0], a[1], a[2]]);
                let data = (0..u32::from(a[3]))
                    .flat_map(|i| {
                        self.mem
                            .get(&(addr + 4 * i))
                            .copied()
                            .unwrap_or(0)
                            .to_be_bytes()
                    })
                    .collect();
                read(self, data);
            }
            // The chip appends to the Tx FIFO; only CLEAR_TX_FIFO empties it.
            WRITE_TX_FIFO => self.tx_fifo.extend_from_slice(a),
            CLEAR_TX_FIFO => self.tx_fifo.clear(),
            SET_RX if self.rx_entry_fails > 0 => self.rx_entry_fails -= 1,
            SET_RX => self.mode = 4,
            SET_TX => self.mode = 5,
            SET_LORA_CAD => {
                if self.cad_stray_first {
                    self.irq |= IRQ_SYNC_WORD_HEADER_VALID;
                    self.cad_later = self.cad_result;
                } else if let Some(det) = self.cad_result {
                    self.irq |= IRQ_CAD_DONE | if det { IRQ_CAD_DETECTED } else { 0 };
                    self.irq |= self.cad_extra_irq;
                }
                if self.cad_goes_silent {
                    self.absent = Some(0);
                }
            }
            GET_RX_PACKET_LENGTH => read(self, self.rx_len.to_be_bytes().to_vec()),
            GET_LORA_PACKET_STATUS => read(self, self.pkt_status.to_vec()),
            GET_RSSI_INST => read(self, std::vec![self.rssi, 0]),
            _ => {}
        }
    }

    /// The answer stream for a window with no command bytes.
    fn answer(&mut self) -> Vec<u8> {
        match self.pending.take() {
            Some((op, data)) => {
                if self.stale > 0 {
                    self.stale -= 1;
                    let mut s = self.stat(CMD_STATUS_OK).to_vec();
                    s.extend(self.irq.to_be_bytes());
                    s.resize(2 + data.len().max(4), 0);
                    return s;
                }
                if op == GET_AND_CLEAR_IRQ {
                    self.irq = 0;
                    if let Some(det) = self.cad_later.take() {
                        self.irq |= IRQ_CAD_DONE | if det { IRQ_CAD_DETECTED } else { 0 };
                    }
                }
                let mut s = self.stat(CMD_STATUS_DATA).to_vec();
                s.extend(data);
                s
            }
            None => {
                let mut s = self.stat(self.last_status).to_vec();
                s.extend(self.irq.to_be_bytes());
                self.log.push(Frame::Status);
                if self.irq & IRQ_CAD_DONE != 0
                    && let Some(b) = self.bad_cad_answer.take()
                {
                    s.fill(b);
                }
                s
            }
        }
    }

    fn seq(&self) -> Vec<Frame> {
        self.log.clone()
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

    fn find(&self, op: u16) -> Option<Vec<u8>> {
        self.cmds().into_iter().rev().find(|c| op_of(c) == op)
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
                    buf[..2].copy_from_slice(&f.stat(f.last_status));
                    if let Some(v) = f.absent {
                        buf.fill(v);
                    }
                }
                Operation::TransferInPlace(buf) => {
                    wake = false;
                    assert!(
                        buf.iter().all(|&b| b == 0),
                        "host clocked non-NOP bytes while reading"
                    );
                    if let Some(v) = f.absent {
                        buf.fill(v);
                        continue;
                    }
                    if w.is_empty() {
                        let s = stream.get_or_insert_with(|| f.answer().into());
                        for b in buf.iter_mut() {
                            *b = s.pop_front().unwrap_or(0);
                        }
                    } else {
                        assert_eq!(op_of(&w), READ_RX_FIFO, "in-window read");
                        assert!(buf.len() <= f.rx_fifo.len(), "FIFO over-read");
                        let rest = f.rx_fifo.split_off(buf.len());
                        buf.copy_from_slice(&f.rx_fifo);
                        f.rx_fifo = rest;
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

type Dut = Lr2021<Spi, Busy, IrqPin, Reset, NoDelay>;

/// The ablabs XIAO nRF52840/nRF54L15 + LR2021 wiring.
const BOARD: Lr2021Config = Lr2021Config {
    irq_dio: 8,
    rf_switch: RfSwitchConfig {
        enable: 0,
        standby: 0,
        rx_lf: 0,
        rx_hf: 0,
        tx_lf: 0,
        tx_hf: 0,
    },
    rx_boosted: true,
};

const HW: LoraHwCaps = LoraHwCaps {
    chip: LoraChipKind::Lr2021,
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

fn dut_with(f: &Shared, board: Lr2021Config) -> Dut {
    Lr2021::new(
        Spi(f.clone()),
        Lr2021Pins {
            busy: Busy(f.clone()),
            irq: IrqPin(f.clone()),
            reset: Reset(f.clone()),
        },
        NoDelay,
        board,
    )
}

fn dut(f: &Shared) -> Dut {
    dut_with(f, BOARD)
}

fn modem() -> ModemConfig {
    ModemConfig {
        freq_hz: 869_618_000,
        bw_hz: 62_500,
        sf: 8,
        cr: 5,
        tx_power_dbm: 22,
        sync_word: 0x12,
        preamble_len: preamble_len_for_sf(8),
    }
}

fn initialised(f: &Shared) -> Dut {
    let mut d = dut(f);
    block_on(d.probe()).unwrap();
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

fn c(b: &[u8]) -> Frame {
    Frame::Cmd(b.to_vec())
}

const CLEAR_ALL: [u8; 6] = [0x01, 0x16, 0xFF, 0xFF, 0x07, 0xFF];

/// The RX modem programme for [`modem`], as literal bytes.
fn rx_programme() -> Vec<Frame> {
    std::vec![
        c(&[0x01, 0x28, 0x00]),
        c(&[0x02, 0x07, 0x00]),
        c(&[0x02, 0x00, 0x33, 0xD5, 0x51, 0x50]),
        c(&[0x02, 0x01, 0x00, 0x07]),
        c(&[0x02, 0x20, 0x83, 0x10]),
        c(&[0x02, 0x21, 0x00, 0x20, 0xFF, 0x02]),
        c(&[0x02, 0x23, 0x12]),
        c(&[0x01, 0x15, 0x08, 0x00, 0x7F, 0x02, 0xC0]),
    ]
}

// --- probe -------------------------------------------------------------

#[test]
fn probe_identifies_without_writing() {
    let f = Fake::lr2021();
    let mut d = dut(&f);
    let info = block_on(d.probe()).unwrap();
    assert_eq!(
        info,
        ChipInfo {
            kind: LoraChipKind::Lr2021,
            version: 0x0118
        }
    );
    assert_eq!(f.borrow().reset_log, [false, true]);
    assert_eq!(f.borrow().seq(), [c(&[0x01, 0x01])]);
    assert_eq!(d.mode(), Mode::Standby);
    assert_eq!(d.info(), Some(info));
}

#[test]
fn probe_retries_a_read_that_lost_the_busy_race() {
    let f = Fake::lr2021();
    f.borrow_mut().stale = 2;
    let mut d = dut(&f);
    assert_eq!(block_on(d.probe()).unwrap().version, 0x0118);
    assert_eq!(f.borrow().cmds(), [[0x01, 0x01]; 3]);

    let f = Fake::lr2021();
    f.borrow_mut().stale = 3;
    let mut d = dut(&f);
    assert!(matches!(
        block_on(d.probe()),
        Err(Error::NotFound {
            stat: [0x04, 0x21],
            ..
        })
    ));
    assert_eq!(f.borrow().cmds(), [[0x01, 0x01]; 3]);
}

#[test]
fn probe_rejects_absent_chip_without_writing() {
    for miso in [0x00u8, 0xFF] {
        let f = Fake::lr2021();
        f.borrow_mut().absent = Some(miso);
        let mut d = dut(&f);
        let err = block_on(d.probe()).unwrap_err();
        assert_eq!(
            err,
            Error::NotFound {
                stat: [miso; 2],
                version: [miso; 2]
            }
        );
        for cmd in f.borrow().cmds() {
            assert_eq!(cmd, [0x01, 0x01], "write during probe");
        }
        // Nothing else may talk to it afterwards.
        f.borrow_mut().log.clear();
        assert_eq!(block_on(d.init(&HW)), Err(Error::NotProbed));
        assert_eq!(block_on(d.standby()), Err(Error::NotProbed));
        assert_eq!(block_on(d.take_irq()), Err(Error::NotProbed));
        assert_eq!(block_on(d.irq_status()), Err(Error::NotProbed));
        assert_eq!(block_on(d.rssi_inst()), Err(Error::NotProbed));
        assert_eq!(block_on(d.errors()), Err(Error::NotProbed));
        assert_eq!(block_on(d.recalibrate()), Err(Error::NotProbed));
        assert!(f.borrow().log.is_empty());
    }
}

#[test]
fn probe_rejects_undefined_chip_mode() {
    // A sleeping chip cannot answer, and 6/7 are not modes.
    for mode in [0u8, 6, 7] {
        let f = Fake::lr2021();
        f.borrow_mut().reset_mode = mode;
        let mut d = dut(&f);
        assert_eq!(
            block_on(d.probe()),
            Err(Error::NotFound {
                stat: [0x06, 0x20 | mode],
                version: [0x01, 0x18]
            })
        );
        assert_eq!(d.info(), None);
    }
    // Any awake mode passes, and any firmware version.
    let f = Fake::lr2021();
    {
        let mut fk = f.borrow_mut();
        fk.reset_mode = 3;
        fk.version = [0x02, 0x05];
    }
    assert_eq!(block_on(dut(&f).probe()).unwrap().version, 0x0205);
}

#[test]
fn busy_stuck_times_out() {
    let f = Fake::lr2021();
    f.borrow_mut().busy_stuck = true;
    let mut d = dut(&f);
    assert_eq!(block_on(d.probe()), Err(Error::BusyTimeout));
    assert!(f.borrow().log.is_empty());
}

// --- init --------------------------------------------------------------

#[test]
fn init_sequence() {
    let f = Fake::lr2021();
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    f.borrow_mut().log.clear();
    block_on(d.init(&HW)).unwrap();
    let fk = f.borrow();
    assert_eq!(fk.reset_log, [false, true, false, true]);

    // Patch RAM: 17 full 32-word blocks and a 16-word tail, contiguous from
    // 0x801000, words big-endian, byte-for-byte the image.
    let blocks: Vec<Vec<u8>> = fk
        .cmds()
        .into_iter()
        .filter(|c| op_of(c) == WRITE_REGMEM32)
        .collect();
    assert_eq!(blocks.len(), 18);
    let mut image = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        let addr = u32::from_be_bytes([0, b[2], b[3], b[4]]);
        assert_eq!(addr, 0x0080_1000 + 128 * i as u32);
        assert_eq!(b.len(), 5 + if i < 17 { 128 } else { 64 });
        image.extend_from_slice(&b[5..]);
    }
    let want: Vec<u8> = pram::PRAM_LR2021
        .iter()
        .flat_map(|w| w.to_be_bytes())
        .collect();
    assert_eq!(image, want);
    assert_eq!(&image[..4], &[0x60, 0x0D, 0xB0, 0x02]);

    let rest: Vec<Frame> = fk
        .seq()
        .into_iter()
        .filter(|fr| !matches!(fr, Frame::Cmd(c) if op_of(c) == WRITE_REGMEM32))
        .collect();
    assert_eq!(
        rest,
        [
            // GetStatus as a command: the cause of the reset is cleared.
            c(&[0x01, 0x00]),
            Frame::Status,
            c(&[0x01, 0x01]),
            c(&[0x01, 0x2D, 0x00]),
            c(&[0x01, 0x06, 0x80, 0x0F, 0xFC, 0x01]),
            c(&[0x01, 0x06, 0x80, 0x0F, 0xF8, 0x01]),
            c(&[0x01, 0x00]),
            Frame::Status,
            // TCXO 1.6 V, 5 ms = 160 000 periods of 32 MHz.
            c(&[0x01, 0x20, 0x00, 0x00, 0x02, 0x71, 0x00]),
            // DIO8 as IRQ, pull-down.
            c(&[0x01, 0x12, 0x08, 0x11]),
            c(&[0x02, 0x06, 0x01]),
            c(&[0x01, 0x11]),
            c(&CLEAR_ALL),
            c(&[0x01, 0x22, 0x6F]),
            c(&[0x01, 0x10]),
            c(&[0x02, 0x07, 0x00]),
            c(&[0x01, 0x11]),
        ]
    );
    drop(fk);
    assert_eq!(
        d.pram_version(),
        Some(PramVersion {
            pram_type: 0x03,
            version: 0x13
        })
    );
    assert!(!d.tcxo_fallback());
    assert!(d.rx_boost());
    assert_eq!(d.mode(), Mode::Standby);
}

#[test]
fn init_skips_pram_for_other_firmware_and_tolerates_a_refusal() {
    let f = Fake::lr2021();
    f.borrow_mut().version = [0x01, 0x19];
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    assert_eq!(f.borrow().count(WRITE_REGMEM32), 0);
    assert_eq!(f.borrow().count(ENABLE_PRAM), 0);
    assert_eq!(d.pram_version(), None);

    let f = Fake::lr2021();
    f.borrow_mut().pram_takes = false;
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    assert_eq!(f.borrow().count(ENABLE_PRAM), 1);
    // Magic word absent: runs unpatched.
    assert_eq!(f.borrow().count(READ_REGMEM32), 2);
    assert_eq!(d.pram_version(), None);
}

#[test]
fn init_falls_back_to_xtal_once() {
    let f = Fake::lr2021();
    f.borrow_mut().xosc_fail_with_tcxo = true;
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    let fk = f.borrow();
    assert_eq!(fk.reset_log.len(), 6, "probe + two init passes");
    assert_eq!(fk.count(SET_TCXO_MODE), 1);
    assert_eq!(fk.count(CALIBRATE), 2);
    assert_eq!(fk.count(WRITE_REGMEM32), 36, "PRAM reloaded after reset");
    // The XTAL pass: Calibrate without a preceding SetTcxoMode.
    let ops = fk.ops();
    let second_reset = ops.iter().rposition(|&o| o == GET_VERSION).unwrap();
    assert!(!ops[second_reset..].contains(&SET_TCXO_MODE));
    drop(fk);
    assert!(d.tcxo_fallback());
    assert_eq!(d.pram_version().map(|p| p.version), Some(0x13));
}

#[test]
fn init_oscillator_failure_is_an_error() {
    let f = Fake::lr2021();
    f.borrow_mut().xosc_fail_always = true;
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    assert_eq!(
        block_on(d.init(&HW)),
        Err(Error::OscillatorFailed(ERR_HF_XOSC_START))
    );
    assert_eq!(f.borrow().count(CALIBRATE), 2);
    assert_eq!(block_on(d.configure(&modem())), Err(Error::NotInitialized));
    // Without a TCXO there is no second pass.
    let f = Fake::lr2021();
    f.borrow_mut().xosc_fail_always = true;
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    let hw = LoraHwCaps { tcxo: None, ..HW };
    assert_eq!(
        block_on(d.init(&hw)),
        Err(Error::OscillatorFailed(ERR_HF_XOSC_START))
    );
    assert_eq!(f.borrow().count(CALIBRATE), 1);
    assert_eq!(f.borrow().count(SET_TCXO_MODE), 0);
}

#[test]
fn init_rejections_send_nothing() {
    let f = Fake::lr2021();
    let mut d = dut(&f);
    assert_eq!(block_on(d.init(&HW)), Err(Error::NotProbed));
    block_on(d.probe()).unwrap();
    f.borrow_mut().log.clear();
    let wrong = LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        ..HW
    };
    assert_eq!(
        block_on(d.init(&wrong)),
        Err(Error::WrongChip(LoraChipKind::Sx1262))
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
    for dio in [0u8, 4, 12] {
        let f = Fake::lr2021();
        let mut d = dut_with(
            &f,
            Lr2021Config {
                irq_dio: dio,
                ..BOARD
            },
        );
        block_on(d.probe()).unwrap();
        f.borrow_mut().log.clear();
        assert_eq!(
            block_on(d.init(&HW)),
            Err(Error::InvalidConfig(ConfigError::IrqDio))
        );
        assert!(f.borrow().log.is_empty());
    }
}

#[test]
fn init_rf_switch_dios_and_irq_pull() {
    let f = Fake::lr2021();
    let board = Lr2021Config {
        irq_dio: 5,
        rf_switch: RfSwitchConfig {
            // DIO5 (the IRQ line: skipped), DIO6, DIO7.
            enable: 0b0000_0111,
            standby: 0b0000_0010,
            rx_lf: 0b0000_0011,
            rx_hf: 0b0000_0010,
            tx_lf: 0b0000_0100,
            tx_hf: 0b0000_0100,
        },
        rx_boosted: false,
    };
    let mut d = dut_with(&f, board);
    block_on(d.probe()).unwrap();
    block_on(d.init(&LoraHwCaps { tcxo: None, ..HW })).unwrap();
    let dio_cmds: Vec<Vec<u8>> = f
        .borrow()
        .cmds()
        .into_iter()
        .filter(|c| matches!(op_of(c), SET_DIO_FUNCTION | SET_DIO_RF_SWITCH_CFG))
        .collect();
    assert_eq!(
        dio_cmds,
        [
            std::vec![0x01, 0x12, 0x06, 0x20],
            // standby | rx_lf | rx_hf.
            std::vec![0x01, 0x13, 0x06, 0b0000_1011],
            std::vec![0x01, 0x12, 0x07, 0x20],
            // tx_lf | tx_hf.
            std::vec![0x01, 0x13, 0x07, 0b0001_0100],
            // DIO5 can only pull up.
            std::vec![0x01, 0x12, 0x05, 0x12],
        ]
    );
    assert!(!d.rx_boost());
}

// --- configure ---------------------------------------------------------

#[test]
fn configure_sequence() {
    let f = Fake::lr2021();
    let mut d = initialised(&f);
    block_on(d.configure(&modem())).unwrap();
    let mut want = std::vec![
        c(&[0x01, 0x28, 0x00]),
        c(&[0x01, 0x11]),
        // 868 then 872 MHz, unused slot.
        c(&[0x01, 0x23, 0x00, 0xD9, 0x00, 0xDA, 0x00, 0x00]),
        Frame::Status,
        c(&[0x01, 0x10]),
    ];
    want.extend(rx_programme());
    want.push(Frame::Status);
    assert_eq!(f.borrow().seq(), want);
    assert_eq!(d.config(), Some(&modem()));
    assert_eq!(d.mode(), Mode::Standby);
    assert_eq!(
        d.caps(),
        ChipCaps {
            needs_agc_reset: false,
            image_cal_on_temp: true,
            cad_base_peak: 54,
            ..ChipCaps::default()
        }
    );
}

#[test]
fn configure_retries_saturated_front_end_calibration() {
    let f = Fake::lr2021();
    let mut d = initialised(&f);
    f.borrow_mut().fe_errors = [ERR_SRC_SATURATION_CALIB, ERR_SRC_SATURATION_CALIB, 0].into();
    block_on(d.configure(&modem())).unwrap();
    assert_eq!(f.borrow().count(CALIBRATE_FRONT_END), 3);
    // Each attempt starts from cleared errors.
    let ops = f.borrow().ops();
    for (i, &o) in ops.iter().enumerate() {
        if o == CALIBRATE_FRONT_END {
            assert_eq!(ops[i - 1], CLEAR_ERRORS);
        }
    }

    let f = Fake::lr2021();
    let mut d = initialised(&f);
    f.borrow_mut().fe_errors =
        std::iter::repeat_n(ERR_SRC_SATURATION_CALIB, FE_CAL_ATTEMPTS).collect();
    assert_eq!(
        block_on(d.configure(&modem())),
        Err(Error::FrontEndCalibration(ERR_SRC_SATURATION_CALIB))
    );
    assert_eq!(f.borrow().count(CALIBRATE_FRONT_END), FE_CAL_ATTEMPTS);
    assert_eq!(d.config(), None);
    assert_eq!(block_on(d.start_rx_continuous()), Err(Error::NotConfigured));
}

#[test]
fn configure_retries_a_refused_front_end_calibration() {
    // The error word varies: with and without the saturation bit.
    for (refusals, word) in [
        (1, 0x8000),
        (2, 0x4000),
        (2, ERR_SRC_SATURATION_CALIB),
        (2, 0),
    ] {
        let f = Fake::lr2021();
        let mut d = initialised(&f);
        f.borrow_mut().fe_rejects = refusals;
        f.borrow_mut().fe_reject_word = word;
        block_on(d.configure(&modem())).unwrap();
        assert_eq!(f.borrow().count(CALIBRATE_FRONT_END), refusals + 1);
        assert_eq!(d.config(), Some(&modem()));
    }
}

/// A chip that was reset has no TCXO: a refusal is no matter of a signal on the air then.
#[test]
fn configure_tells_a_reset_chip_by_its_first_refused_calibration() {
    let f = Fake::lr2021();
    let mut d = initialised(&f);
    f.borrow_mut().cause = RESET_POWER;
    f.borrow_mut().fe_rejects = usize::MAX;
    let e = block_on(d.configure(&modem())).unwrap_err();
    assert_eq!(e, Error::SettingsLost);
    assert_eq!(<Dut as LoRaChip>::error_health(&e), ChipHealth::Reset);
    assert_eq!(f.borrow().count(CALIBRATE_FRONT_END), 1);
    assert_eq!(d.config(), None);
}

/// Refused every time: bounded, and the driver neither receives nor transmits afterwards.
#[test]
fn configure_front_end_calibration_refused() {
    let f = Fake::lr2021();
    let mut d = initialised(&f);
    f.borrow_mut().fe_rejects = usize::MAX;
    assert_eq!(
        block_on(d.configure(&modem())),
        Err(Error::FrontEndCalibrationRejected(0))
    );
    assert_eq!(f.borrow().count(CALIBRATE_FRONT_END), FE_CAL_ATTEMPTS);
    assert_eq!(block_on(d.start_rx_continuous()), Err(Error::NotConfigured));
    assert_eq!(block_on(d.start_tx(&[1])), Err(Error::NotConfigured));
    assert_eq!(f.borrow().count(SET_RX) + f.borrow().count(SET_TX), 0);
}

#[test]
fn configure_rejects_each_bad_parameter() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    let m = modem();
    let cases = [
        (
            ModemConfig {
                freq_hz: 149_999_999,
                ..m
            },
            ConfigError::Frequency,
        ),
        (
            ModemConfig {
                freq_hz: 960_000_001,
                ..m
            },
            ConfigError::Frequency,
        ),
        (
            ModemConfig {
                freq_hz: 1_500_000_000,
                ..m
            },
            ConfigError::Frequency,
        ),
        (
            ModemConfig {
                freq_hz: 2_500_000_001,
                ..m
            },
            ConfigError::Frequency,
        ),
        (ModemConfig { bw_hz: 7_812, ..m }, ConfigError::Bandwidth),
        (ModemConfig { bw_hz: 0, ..m }, ConfigError::Bandwidth),
        (ModemConfig { sf: 4, ..m }, ConfigError::SpreadingFactor),
        (ModemConfig { sf: 13, ..m }, ConfigError::SpreadingFactor),
        (ModemConfig { cr: 4, ..m }, ConfigError::CodingRate),
        (ModemConfig { cr: 9, ..m }, ConfigError::CodingRate),
        (
            ModemConfig {
                tx_power_dbm: 23,
                ..m
            },
            ConfigError::TxPower,
        ),
        (
            ModemConfig {
                tx_power_dbm: -11,
                ..m
            },
            ConfigError::TxPower,
        ),
        (
            ModemConfig {
                preamble_len: 0,
                ..m
            },
            ConfigError::Preamble,
        ),
    ];
    for (cfg, e) in cases {
        assert_eq!(
            block_on(d.configure(&cfg)),
            Err(Error::InvalidConfig(e)),
            "{cfg:?}"
        );
    }
    assert!(f.borrow().log.is_empty(), "validation before bus traffic");
    assert_eq!(d.config(), Some(&modem()));
}

#[test]
fn configure_power_limits_by_band_and_board() {
    let f = Fake::lr2021();
    let mut d = initialised(&f);
    let hf = ModemConfig {
        freq_hz: 2_440_000_000,
        bw_hz: 812_000,
        tx_power_dbm: 13,
        ..modem()
    };
    assert_eq!(
        block_on(d.configure(&hf)),
        Err(Error::InvalidConfig(ConfigError::TxPower))
    );
    block_on(d.configure(&ModemConfig {
        tx_power_dbm: 12,
        ..hf
    }))
    .unwrap();
    // HF calibration point and RX path.
    assert_eq!(
        f.borrow().find(CALIBRATE_FRONT_END).unwrap(),
        [0x01, 0x23, 0x82, 0x62, 0x80, 0x00, 0x80, 0x00]
    );
    assert_eq!(
        f.borrow().find(SET_RX_PATH).unwrap(),
        [0x02, 0x01, 0x01, 0x07]
    );
    assert_eq!(
        f.borrow().find(SET_LORA_MODULATION_PARAMS).unwrap(),
        [0x02, 0x20, 0x8F, 0x10]
    );

    let f = Fake::lr2021();
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    block_on(d.init(&LoraHwCaps {
        max_power_dbm: 14,
        ..HW
    }))
    .unwrap();
    assert_eq!(
        block_on(d.configure(&modem())),
        Err(Error::InvalidConfig(ConfigError::TxPower))
    );
    block_on(d.configure(&ModemConfig {
        tx_power_dbm: 14,
        ..modem()
    }))
    .unwrap();
}

#[test]
fn operations_need_configuration() {
    let f = Fake::lr2021();
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    assert_eq!(block_on(d.configure(&modem())), Err(Error::NotInitialized));
    assert_eq!(block_on(d.recalibrate()), Err(Error::NotInitialized));
    block_on(d.init(&HW)).unwrap();
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.start_rx_continuous()), Err(Error::NotConfigured));
    assert_eq!(block_on(d.start_tx(&[1])), Err(Error::NotConfigured));
    assert_eq!(
        block_on(d.cad(&cad_params_for(&modem()))),
        Err(Error::NotConfigured)
    );
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::NotConfigured));
    assert!(f.borrow().log.is_empty());
    assert_eq!(d.caps().cad_base_peak, 0);
}

// --- RX ----------------------------------------------------------------

#[test]
fn continuous_rx_sequence() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED;
    block_on(d.start_rx_continuous()).unwrap();
    let mut want = std::vec![c(&[0x01, 0x28, 0x00]), c(&CLEAR_ALL), c(&[0x01, 0x1E])];
    want.extend(rx_programme());
    want.push(c(&[0x02, 0x0C, 0xFF, 0xFF, 0xFF]));
    want.push(c(&CLEAR_ALL));
    want.push(Frame::Status);
    assert_eq!(f.borrow().seq(), want);
    assert_eq!(f.borrow().irq, 0, "stale IRQs cleared");
    assert_eq!(d.mode(), Mode::Rx);
}

#[test]
fn irq_take_status_and_clear() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED | IRQ_SYNC_WORD_HEADER_VALID;
    f.borrow_mut().log.clear();
    // Non-destructive status: a bare status window.
    assert_eq!(
        block_on(d.irq_status()).unwrap(),
        Irq::PREAMBLE_DETECTED | Irq::HEADER_VALID
    );
    assert_eq!(f.borrow().seq(), [Frame::Status]);
    assert_ne!(f.borrow().irq, 0);
    // Targeted clear.
    block_on(d.clear_irq(Irq::PREAMBLE_DETECTED)).unwrap();
    assert_eq!(
        f.borrow().find(CLEAR_IRQ).unwrap(),
        [0x01, 0x16, 0x00, 0x00, 0x00, 0x20]
    );
    assert_eq!(f.borrow().irq, IRQ_SYNC_WORD_HEADER_VALID);
    f.borrow_mut().log.clear();
    block_on(d.clear_irq(Irq::empty())).unwrap();
    assert!(f.borrow().log.is_empty());
    // wait_irq: the IRQ line is high (HEADER_VALID is routed); read+clear.
    assert_eq!(block_on(d.wait_irq()).unwrap(), Irq::HEADER_VALID);
    assert_eq!(f.borrow().seq(), [c(&[0x01, 0x17])]);
    assert_eq!(f.borrow().irq, 0);
    // Nothing pending: one read, nothing else.
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.take_irq()).unwrap(), Irq::empty());
    assert_eq!(f.borrow().seq(), [c(&[0x01, 0x17])]);
}

#[test]
fn take_irq_reads_and_clears_chip_errors() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    {
        let mut fk = f.borrow_mut();
        fk.irq = IRQ_CMD_ERROR;
        fk.errors = 0x0200;
        fk.log.clear();
    }
    assert_eq!(block_on(d.take_irq()).unwrap(), Irq::empty());
    assert_eq!(
        f.borrow().seq(),
        [c(&[0x01, 0x17]), c(&[0x01, 0x10]), c(&[0x01, 0x11])]
    );
    assert_eq!(d.last_errors(), 0x0200);
    assert_eq!(f.borrow().errors, 0);
}

#[test]
fn take_irq_header_error_drops_the_rx_fifo() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().irq = IRQ_LORA_HEADER_ERROR;
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.take_irq()).unwrap(), Irq::HEADER_ERR);
    assert_eq!(f.borrow().seq(), [c(&[0x01, 0x17]), c(&[0x01, 0x1E])]);
    // With RX_DONE the FIFO is left for read_rx.
    f.borrow_mut().irq = IRQ_RX_DONE | IRQ_CRC_ERROR;
    f.borrow_mut().log.clear();
    block_on(d.take_irq()).unwrap();
    assert_eq!(f.borrow().seq(), [c(&[0x01, 0x17])]);
}

#[test]
fn take_irq_retries_a_stale_answer() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().irq = IRQ_RX_DONE;
    f.borrow_mut().stale = 1;
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.take_irq()).unwrap(), Irq::RX_DONE);
    assert_eq!(f.borrow().cmds(), [[0x01, 0x17], [0x01, 0x17]]);
}

fn arm_frame(f: &Shared, irq: u32, len: u16, status0: u8) {
    let mut fk = f.borrow_mut();
    fk.irq = irq;
    fk.rx_len = len;
    // CRC flag + CR, len, SNR -2.5 dB, RSSI pkt -90, signal -95, -, +256 Hz.
    fk.pkt_status = [status0, len as u8, 0xF6, 90, 95, 0, 0x00, 0x01, 0x00];
    fk.rx_fifo = (0..len).map(|i| i as u8).collect();
}

#[test]
fn read_rx_good_frame() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    arm_frame(&f, IRQ_RX_DONE, 20, 0x11);
    assert_eq!(block_on(d.wait_irq()).unwrap(), Irq::RX_DONE);
    f.borrow_mut().log.clear();
    let mut buf = [0xAAu8; 255];
    let meta = block_on(d.read_rx(&mut buf)).unwrap();
    assert_eq!(
        meta,
        RxMeta {
            len: 20,
            snr_q4: -10,
            rssi_dbm: -90
        }
    );
    assert_eq!(&buf[..20], &(0..20).collect::<Vec<u8>>()[..]);
    assert_eq!(buf[20], 0xAA, "nothing past the frame touched");
    assert_eq!(
        f.borrow().seq(),
        [c(&[0x02, 0x12]), c(&[0x02, 0x2A]), c(&[0x00, 0x01])]
    );
    assert!(f.borrow().rx_fifo.is_empty());
    assert_eq!(d.last_freq_offset_hz(), Some(256));
    // Consumed.
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::NoFrame));
    assert_eq!(d.mode(), Mode::Rx);
}

#[test]
fn read_rx_prefers_stronger_signal_rssi_below_zero_snr() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    arm_frame(&f, IRQ_RX_DONE, 5, 0x11);
    f.borrow_mut().pkt_status[3] = 100;
    f.borrow_mut().pkt_status[6] = 0x7F; // implausible offset
    block_on(d.take_irq()).unwrap();
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)).unwrap().rssi_dbm, -95);
    assert_eq!(d.last_freq_offset_hz(), None);
    // SNR -0.5 dB rounds to 0: packet RSSI kept.
    arm_frame(&f, IRQ_RX_DONE, 5, 0x11);
    {
        let mut fk = f.borrow_mut();
        fk.pkt_status[2] = 0xFE;
        fk.pkt_status[3] = 100;
    }
    block_on(d.take_irq()).unwrap();
    assert_eq!(block_on(d.read_rx(&mut buf)).unwrap().rssi_dbm, -100);
}

#[test]
fn read_rx_rejections() {
    let cases: [(u32, u16, u8, Error<Infallible>, bool); 6] = [
        (IRQ_RX_DONE | IRQ_CRC_ERROR, 20, 0x11, Error::Crc, true),
        (
            IRQ_RX_DONE | IRQ_LORA_HEADER_ERROR,
            20,
            0x11,
            Error::Header,
            true,
        ),
        (
            IRQ_RX_DONE | IRQ_CRC_ERROR | IRQ_LORA_HEADER_ERROR,
            20,
            0x11,
            Error::Crc,
            true,
        ),
        (IRQ_RX_DONE, 0, 0x11, Error::InvalidFrameLength(0), true),
        (IRQ_RX_DONE, 300, 0x11, Error::InvalidFrameLength(300), true),
        (IRQ_RX_DONE, 20, 0x01, Error::HeaderWithoutCrc, true),
    ];
    for (irq, len, st0, want, drops_fifo) in cases {
        let f = Fake::lr2021();
        let mut d = ready(&f);
        block_on(d.start_rx_continuous()).unwrap();
        arm_frame(&f, irq, len.min(255), st0);
        f.borrow_mut().rx_len = len;
        block_on(d.take_irq()).unwrap();
        let clears = f.borrow().rx_fifo_clears;
        let mut buf = [0u8; 255];
        assert_eq!(block_on(d.read_rx(&mut buf)), Err(want));
        assert_eq!(f.borrow().count(READ_RX_FIFO), 0, "{want:?}");
        assert_eq!(f.borrow().rx_fifo_clears - clears, usize::from(drops_fifo));
    }
    let f = Fake::lr2021();
    let mut d = ready(&f);
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::NoFrame));
    assert!(f.borrow().log.is_empty());
}

/// The plain `read_rx` traffic on a rejected frame, command by command: the payload CRC and
/// header errors clear the FIFO without reading anything, a header without a CRC reads the
/// length and status first (as before damaged capture existed), and a bad length now clears too.
#[test]
fn read_rx_rejection_traffic() {
    let clear = c(&CLEAR_RX_FIFO.to_be_bytes());
    let len = c(&GET_RX_PACKET_LENGTH.to_be_bytes());
    let status = c(&GET_LORA_PACKET_STATUS.to_be_bytes());
    let cases = [
        (
            IRQ_RX_DONE | IRQ_CRC_ERROR,
            20,
            0x11,
            std::vec![clear.clone()],
        ),
        (
            IRQ_RX_DONE | IRQ_LORA_HEADER_ERROR,
            20,
            0x11,
            std::vec![clear.clone()],
        ),
        (
            IRQ_RX_DONE,
            20,
            0x01,
            std::vec![len.clone(), status.clone(), clear.clone()],
        ),
        (IRQ_RX_DONE, 0, 0x11, std::vec![len.clone(), clear.clone()]),
    ];
    for (irq, n, st0, want) in cases {
        let f = Fake::lr2021();
        let mut d = ready(&f);
        block_on(d.start_rx_continuous()).unwrap();
        arm_frame(&f, irq, n, st0);
        block_on(d.take_irq()).unwrap();
        f.borrow_mut().log.clear();
        let mut buf = [0u8; 255];
        assert!(block_on(d.read_rx(&mut buf)).is_err());
        assert_eq!(f.borrow().seq(), want, "irq {irq:#x} len {n} st0 {st0:#x}");
    }
}

/// Arms a frame and reads it with `read_rx_any`, returning the result and the FIFO clears it took.
fn read_any(
    irq: u32,
    len: u16,
    st0: u8,
) -> (Shared, Result<RxRead, Error<Infallible>>, usize, [u8; 255]) {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    arm_frame(&f, irq, len.min(255), st0);
    f.borrow_mut().rx_len = len;
    block_on(d.take_irq()).unwrap();
    let clears = f.borrow().rx_fifo_clears;
    let mut buf = [0u8; 255];
    let r = block_on(d.read_rx_any(&mut buf));
    let taken = f.borrow().rx_fifo_clears - clears;
    (f, r, taken, buf)
}

#[test]
fn read_rx_any_returns_a_crc_failed_frame_as_damaged_and_clears_the_fifo() {
    let (f, r, clears, buf) = read_any(IRQ_RX_DONE | IRQ_CRC_ERROR, 20, 0x11);
    let meta = RxMeta {
        len: 20,
        snr_q4: -10,
        rssi_dbm: -90,
    };
    assert_eq!(r, Ok(RxRead::Damaged(meta)));
    assert_eq!(&buf[..20], &(0..20).collect::<Vec<u8>>()[..]);
    assert_eq!(f.borrow().count(READ_RX_FIFO), 1);
    assert_eq!(clears, 1);
}

#[test]
fn read_rx_any_reads_a_clean_frame_as_clean_without_clearing() {
    let (_, r, clears, buf) = read_any(IRQ_RX_DONE, 20, 0x11);
    assert!(matches!(r, Ok(RxRead::Clean(m)) if m.len == 20));
    assert_eq!(&buf[..20], &(0..20).collect::<Vec<u8>>()[..]);
    assert_eq!(clears, 0);
}

#[test]
fn read_rx_any_rejections_clear_the_fifo_and_read_nothing() {
    let cases: [(u32, u16, u8, Error<Infallible>); 6] = [
        (
            IRQ_RX_DONE | IRQ_CRC_ERROR | IRQ_LORA_HEADER_ERROR,
            20,
            0x11,
            Error::Crc,
        ),
        (IRQ_RX_DONE | IRQ_LORA_HEADER_ERROR, 20, 0x11, Error::Header),
        // CRC error, length 0 and over 255.
        (
            IRQ_RX_DONE | IRQ_CRC_ERROR,
            0,
            0x11,
            Error::InvalidFrameLength(0),
        ),
        (
            IRQ_RX_DONE | IRQ_CRC_ERROR,
            300,
            0x11,
            Error::InvalidFrameLength(300),
        ),
        // The header announces no CRC.
        (IRQ_RX_DONE | IRQ_CRC_ERROR, 20, 0x01, Error::Crc),
        (IRQ_RX_DONE, 20, 0x01, Error::HeaderWithoutCrc),
    ];
    for (irq, len, st0, want) in cases {
        let (f, r, clears, _) = read_any(irq, len, st0);
        assert_eq!(r, Err(want), "{want:?}");
        assert_eq!(f.borrow().count(READ_RX_FIFO), 0, "{want:?}");
        assert_eq!(clears, 1, "{want:?}");
    }
}

// --- CAD ---------------------------------------------------------------

#[test]
fn cad_free_busy_and_timeout() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    let p = cad_params_for(&modem());
    assert_eq!(
        p,
        CadParams {
            det_peak: 54,
            det_min: 0,
            symbols: 4
        }
    );
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().cad_result = Some(false);
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.cad(&p)), Ok(false));
    assert_eq!(
        f.borrow().seq(),
        [
            c(&[0x01, 0x28, 0x00]),
            c(&[0x02, 0x27, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00, 54]),
            c(&CLEAR_ALL),
            Frame::Status,
            c(&[0x02, 0x28]),
            c(&[0x01, 0x17]),
        ]
    );
    assert_eq!(d.mode(), Mode::Standby);

    // From standby there is no extra SetStandby; activity detected.
    f.borrow_mut().cad_result = Some(true);
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.cad(&CadParams { det_peak: 60, ..p })), Ok(true));
    assert_eq!(
        f.borrow().cmds()[0],
        [0x02, 0x27, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00, 60]
    );

    // No CAD_DONE: timeout, back to standby.
    f.borrow_mut().cad_result = None;
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.cad(&p)), Err(Error::CadTimeout));
    assert_eq!(f.borrow().cmds().last().unwrap(), &[0x01, 0x28, 0x00]);
    assert_eq!(d.mode(), Mode::Standby);

    // det_peak 0 selects the table; symbol counts outside 1/2/4/8/16 fail.
    f.borrow_mut().cad_result = Some(false);
    block_on(d.cad(&CadParams {
        det_peak: 0,
        symbols: 2,
        ..p
    }))
    .unwrap();
    assert_eq!(
        f.borrow().find(SET_LORA_CAD_PARAMS).unwrap(),
        [0x02, 0x27, 0x02, 0x08, 0x00, 0x00, 0x00, 0x00, 58]
    );
    f.borrow_mut().log.clear();
    for symbols in [0u8, 3, 5, 32] {
        assert_eq!(
            block_on(d.cad(&CadParams { symbols, ..p })),
            Err(Error::InvalidConfig(ConfigError::CadSymbols))
        );
    }
    assert!(f.borrow().log.is_empty());
}

// --- CAD then TX ---------------------------------------------------------

#[test]
fn cad_then_tx_clear_starts_tx() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    let p = cad_params_for(&modem());
    let frame = [0x11u8, 0x00, 1, 2, 3];
    f.borrow_mut().cad_result = Some(false);
    // Bytes of a stale frame left in the FIFO must not go out.
    f.borrow_mut().tx_fifo.extend_from_slice(&[0xEE; 4]);
    assert_eq!(block_on(d.cad_then_tx(&p, &frame)), Ok(CadTx::Started));
    assert_eq!(d.mode(), Mode::Tx);
    assert_eq!(f.borrow().tx_fifo, frame);
    assert_eq!(f.borrow().count(SET_TX), 0);

    let ops = f.borrow().ops();
    let clear = ops.iter().position(|&o| o == CLEAR_TX_FIFO).unwrap();
    let write = ops.iter().position(|&o| o == WRITE_TX_FIFO).unwrap();
    let cadp = ops.iter().position(|&o| o == SET_LORA_CAD_PARAMS).unwrap();
    let cad = ops.iter().position(|&o| o == SET_LORA_CAD).unwrap();
    assert!(clear < write && write < cadp && cadp < cad);
    assert_eq!(f.borrow().count(SET_LORA_CAD_PARAMS), 1);

    // Exit mode TX; timeout = (airtime + 25% + 50 ms) * 32 000 periods.
    let air = airtime_ms(&modem(), frame.len());
    let steps = (u64::from(air + air / 4) + 50) * 32_000;
    let [.., t2, t1, t0] = steps.to_be_bytes();
    assert_eq!(
        f.borrow().find(SET_LORA_CAD_PARAMS).unwrap(),
        [0x02, 0x27, 0x04, 0x08, 0x10, t2, t1, t0, 54]
    );
    assert_ne!((t2, t1, t0), (0, 0, 0));
}

#[test]
fn cad_then_tx_busy_returns_to_standby() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    let p = cad_params_for(&modem());
    f.borrow_mut().cad_result = Some(true);
    assert_eq!(block_on(d.cad_then_tx(&p, &[1, 2, 3])), Ok(CadTx::Busy));
    assert_eq!(d.mode(), Mode::Standby);
    assert_eq!(f.borrow().count(SET_TX), 0);
}

#[test]
fn cad_then_tx_busy_then_clear_sends_only_the_new_frame() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    let p = cad_params_for(&modem());
    f.borrow_mut().cad_result = Some(true);
    assert_eq!(block_on(d.cad_then_tx(&p, &[0xAA, 1, 2])), Ok(CadTx::Busy));
    // The refused frame was staged; the next one replaces it, never follows it.
    f.borrow_mut().cad_result = Some(false);
    let frame = [0xBBu8, 9, 8, 7];
    assert_eq!(block_on(d.cad_then_tx(&p, &frame)), Ok(CadTx::Started));
    assert_eq!(f.borrow().tx_fifo, frame);
}

#[test]
fn cad_then_tx_waits_again_after_an_irq_that_is_not_cad_done() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    let p = cad_params_for(&modem());
    {
        let mut st = f.borrow_mut();
        st.cad_stray_first = true;
        st.cad_result = Some(false);
    }
    assert_eq!(block_on(d.cad_then_tx(&p, &[1, 2, 3])), Ok(CadTx::Started));
    assert_eq!(d.mode(), Mode::Tx);
    // The first is read with its error word and cleared, the CAD's own is not read that way.
    assert_eq!(f.borrow().count(GET_AND_CLEAR_IRQ), 1);
}

/// The chip is on the air once the CAD is over: a verdict lost to a bad answer would have the frame
/// sent again after its end.
#[test]
fn cad_then_tx_asks_again_after_a_bad_answer_and_keeps_the_tx_done() {
    for bad in [0x00, 0xFF] {
        for heard in [false, true] {
            let f = Fake::lr2021();
            let mut d = ready(&f);
            let p = cad_params_for(&modem());
            {
                let mut st = f.borrow_mut();
                st.cad_result = Some(heard);
                st.bad_cad_answer = Some(bad);
                // A frame shorter than the time until the driver looks.
                st.cad_extra_irq = if heard { 0 } else { IRQ_TX_DONE };
            }
            let want = if heard { CadTx::Busy } else { CadTx::Started };
            assert_eq!(block_on(d.cad_then_tx(&p, &[1, 2, 3])), Ok(want));
            assert_eq!(f.borrow().bad_cad_answer, None);
            assert_eq!(f.borrow().irq & (IRQ_CAD_DONE | IRQ_CAD_DETECTED), 0);
            if !heard {
                assert_eq!(block_on(d.take_irq()), Ok(Irq::TX_DONE));
            }
        }
    }
}

/// An error latched beside CAD_DONE would hold the IRQ line high while the frame is on the air.
#[test]
fn cad_then_tx_clears_all_but_the_end_of_the_transmission() {
    let others = IRQ_ERROR | IRQ_CMD_ERROR | IRQ_SYNC_WORD_HEADER_VALID | IRQ_PREAMBLE_DETECTED;
    for end in [0, IRQ_TX_DONE, IRQ_TIMEOUT] {
        let f = Fake::lr2021();
        let mut d = ready(&f);
        f.borrow_mut().cad_result = Some(false);
        f.borrow_mut().cad_extra_irq = others | end;
        assert_eq!(
            block_on(d.cad_then_tx(&cad_params_for(&modem()), &[1, 2, 3])),
            Ok(CadTx::Started)
        );
        assert_eq!(f.borrow().irq, end);
    }
}

/// No answer at all: the chip is told to stop at once, not after the CAD's time limit.
#[test]
fn cad_then_tx_stops_the_chip_when_the_verdict_cannot_be_read() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    f.borrow_mut().cad_result = Some(false);
    f.borrow_mut().cad_goes_silent = true;
    assert_eq!(
        block_on(d.cad_then_tx(&cad_params_for(&modem()), &[1, 2, 3])),
        Err(Error::CadTimeout)
    );
    assert_eq!(f.borrow().cmds().last().unwrap(), &[0x01, 0x28, 0x00]);
    assert_eq!(f.borrow().count(GET_AND_CLEAR_IRQ), 0);
}

#[test]
fn a_busy_line_that_never_falls_counts_as_no_answer() {
    let f = Fake::lr2021();
    let mut d = initialised(&f);
    f.borrow_mut().busy_stuck = true;
    let e = block_on(d.configure(&modem())).unwrap_err();
    assert_eq!(e, Error::BusyTimeout);
    assert_eq!(<Dut as LoRaChip>::error_health(&e), ChipHealth::NoAnswer);
}

#[test]
fn cad_then_tx_no_cad_done_times_out_to_standby() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    let p = cad_params_for(&modem());
    f.borrow_mut().cad_result = None;
    assert_eq!(
        block_on(d.cad_then_tx(&p, &[1, 2, 3])),
        Err(Error::CadTimeout)
    );
    assert_eq!(f.borrow().cmds().last().unwrap(), &[0x01, 0x28, 0x00]);
    assert_eq!(d.mode(), Mode::Standby);
}

#[test]
fn cad_then_tx_over_the_ceiling_is_unsupported_without_spi() {
    let f = Fake::lr2021();
    let mut d = initialised(&f);
    let slow = ModemConfig {
        sf: 12,
        bw_hz: 31_250,
        cr: 8,
        preamble_len: 16,
        ..modem()
    };
    block_on(d.configure(&slow)).unwrap();
    f.borrow_mut().log.clear();
    let p = cad_params_for(&slow);
    assert_eq!(
        block_on(d.cad_then_tx(&p, &[0u8; 255])),
        Ok(CadTx::Unsupported)
    );
    assert!(f.borrow().log.is_empty());
}

#[test]
fn cad_then_tx_rejections_send_nothing() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    let p = cad_params_for(&modem());
    assert_eq!(
        block_on(d.cad_then_tx(&CadParams { symbols: 3, ..p }, &[1])),
        Err(Error::InvalidConfig(ConfigError::CadSymbols))
    );
    assert!(f.borrow().log.is_empty());
    assert_eq!(
        block_on(d.cad_then_tx(&p, &[])),
        Err(Error::InvalidLength(0))
    );
    assert_eq!(f.borrow().count(SET_LORA_CAD), 0);
}

// --- TX ----------------------------------------------------------------

/// A packet left in the Tx FIFO (a Tx timeout or an abort) is never sent in
/// place of the next one.
#[test]
fn every_tx_clears_the_fifo_first() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_tx(&[0xAA, 1, 2])).unwrap();
    // The first packet is never sent (no TX_DONE); the next write starts clean.
    block_on(d.start_tx(&[0xBB, 9])).unwrap();
    assert_eq!(f.borrow().tx_fifo, [0xBB, 9]);
}

#[test]
fn tx_sequence() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    let frame = [0x11u8, 0x00, 1, 2, 3];
    block_on(d.start_tx(&frame)).unwrap();
    let mut want = std::vec![c(&[0x01, 0x28, 0x00]), c(&[0x01, 0x11]), c(&CLEAR_ALL)];
    let mut prog = rx_programme();
    let dio = prog.pop().unwrap();
    want.extend(prog);
    want.push(c(&[0x02, 0x02, 0x00, 0x77, 0x10]));
    want.push(c(&[0x02, 0x03, 0x2C, 0x05]));
    want.push(dio);
    want.push(c(&[0x02, 0x21, 0x00, 0x20, 0x05, 0x02]));
    want.push(c(&[0x01, 0x1F]));
    want.push(c(&[0x00, 0x02, 0x11, 0x00, 1, 2, 3]));
    want.push(c(&[0x01, 0x11]));
    want.push(c(&CLEAR_ALL));
    want.push(Frame::Status);
    // 5 s floor = 163 840 RTC steps.
    want.push(c(&[0x02, 0x0D, 0x02, 0x80, 0x00]));
    assert_eq!(f.borrow().seq(), want);
    assert_eq!(f.borrow().tx_fifo, frame);
    assert_eq!(d.mode(), Mode::Tx);

    f.borrow_mut().irq = IRQ_TX_DONE;
    assert_eq!(block_on(d.wait_irq()).unwrap(), Irq::TX_DONE);
    assert_eq!(d.mode(), Mode::Standby);
    // The next RX entry restores payload length 255.
    f.borrow_mut().log.clear();
    block_on(d.start_rx_continuous()).unwrap();
    assert_eq!(
        f.borrow().find(SET_LORA_PACKET_PARAMS).unwrap(),
        [0x02, 0x21, 0x00, 0x20, 0xFF, 0x02]
    );
}

#[test]
fn tx_timeout_irq_ends_tx() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_tx(&[1, 2, 3])).unwrap();
    f.borrow_mut().irq = IRQ_TIMEOUT;
    assert_eq!(block_on(d.wait_irq()).unwrap(), Irq::TIMEOUT);
    assert_eq!(d.mode(), Mode::Standby);
}

#[test]
fn tx_timeout_scales_with_airtime() {
    let f = Fake::lr2021();
    let mut d = initialised(&f);
    let slow = ModemConfig {
        sf: 12,
        bw_hz: 31_250,
        cr: 8,
        preamble_len: 16,
        ..modem()
    };
    block_on(d.configure(&slow)).unwrap();
    block_on(d.start_tx(&[0u8; 255])).unwrap();
    let air = airtime_ms(&slow, 255);
    assert!(air > 5000);
    let steps = tables::ms_to_rtc_steps24(air + air / 4 + 500);
    let [_, t2, t1, t0] = steps.to_be_bytes();
    assert_eq!(f.borrow().find(SET_TX).unwrap(), [0x02, 0x0D, t2, t1, t0]);
}

#[test]
fn tx_rejects_bad_lengths() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    assert_eq!(block_on(d.start_tx(&[])), Err(Error::InvalidLength(0)));
    assert_eq!(
        block_on(d.start_tx(&[0; 256])),
        Err(Error::InvalidLength(256))
    );
    assert!(f.borrow().log.is_empty());
    block_on(d.start_tx(&[0; 255])).unwrap();
    assert_eq!(f.borrow().tx_fifo.len(), 255);
}

// --- misc ----------------------------------------------------------------

#[test]
fn standby_rssi_errors_and_status() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().rssi = 120;
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.rssi_inst()), Ok(-120));
    assert_eq!(f.borrow().seq(), [c(&[0x02, 0x0B])]);
    f.borrow_mut().irq = IRQ_RX_DONE;
    assert_eq!(
        block_on(d.status()),
        Ok(Status {
            cmd_status: CMD_STATUS_DATA,
            chip_mode: 4,
            was_reset: false,
            irq: IRQ_RX_DONE
        })
    );
    f.borrow_mut().errors = 0x0040;
    assert_eq!(block_on(d.errors()), Ok(0x0040));
    f.borrow_mut().log.clear();
    block_on(d.standby()).unwrap();
    assert_eq!(f.borrow().seq(), [c(&[0x01, 0x28, 0x00])]);
    assert_eq!(d.mode(), Mode::Standby);
}

#[test]
fn recalibrate_sequence() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().log.clear();
    block_on(d.recalibrate()).unwrap();
    assert_eq!(
        f.borrow().seq(),
        [
            c(&[0x01, 0x27, 0x02, 0x00, 0x00, 0x00, 0x00]),
            Frame::Wake,
            c(&[0x01, 0x28, 0x00]),
            c(&[0x01, 0x22, 0x6F]),
            c(&[0x02, 0x01, 0x00, 0x07]),
            c(&[0x01, 0x11]),
            c(&[0x01, 0x23, 0x00, 0xD9, 0x00, 0xDA, 0x00, 0x00]),
            Frame::Status,
            c(&[0x01, 0x10]),
        ]
    );
    assert_eq!(d.mode(), Mode::Standby);
    // Without boost, no SetRxPath.
    block_on(d.set_rx_boost(false)).unwrap();
    f.borrow_mut().log.clear();
    block_on(d.recalibrate()).unwrap();
    assert_eq!(f.borrow().count(SET_RX_PATH), 0);
}

#[test]
fn rx_boost_toggle() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    assert!(d.rx_boost());
    // Not receiving: recorded only.
    block_on(d.set_rx_boost(false)).unwrap();
    assert!(f.borrow().log.is_empty());
    block_on(d.start_rx_continuous()).unwrap();
    assert_eq!(
        f.borrow().find(SET_RX_PATH).unwrap(),
        [0x02, 0x01, 0x00, 0x00]
    );
    // Receiving: applied now; unchanged value sends nothing.
    f.borrow_mut().log.clear();
    block_on(d.set_rx_boost(true)).unwrap();
    let boost_on = c(&[0x02, 0x01, 0x00, 0x07]);
    assert_eq!(f.borrow().seq(), [boost_on, Frame::Status]);
    f.borrow_mut().log.clear();
    block_on(d.set_rx_boost(true)).unwrap();
    assert!(f.borrow().log.is_empty());
}

#[test]
fn trait_boost_matches_inherent() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().log.clear();
    block_on(LoRaChip::set_rx_boosted(&mut d, false)).unwrap();
    assert!(!d.rx_boost());
    let boost_off = c(&[0x02, 0x01, 0x00, 0x00]);
    assert_eq!(f.borrow().seq(), [boost_off, Frame::Status]);
}

/// The caller then starts RX again, which writes it.
#[test]
fn a_boost_the_chip_did_not_hear_is_an_error() {
    for miso in [0x00, 0xFF] {
        let f = Fake::lr2021();
        let mut d = ready(&f);
        block_on(d.start_rx_continuous()).unwrap();
        f.borrow_mut().absent = Some(miso);
        assert_eq!(block_on(d.set_rx_boost(false)), Err(Error::NotReceiving));
        f.borrow_mut().absent = None;
        block_on(d.start_rx_continuous()).unwrap();
        assert_eq!(
            f.borrow().find(SET_RX_PATH).unwrap(),
            [0x02, 0x01, 0x00, 0x00]
        );
    }
}

#[test]
fn sleep_without_retention_forgets_init() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    f.borrow_mut().log.clear();
    block_on(LoRaChip::sleep(&mut d)).unwrap();
    assert_eq!(
        f.borrow().find(SET_SLEEP).unwrap(),
        [0x01, 0x27, 0x00, 0, 0, 0, 0]
    );
    assert_eq!(d.mode(), Mode::Unknown);
    assert_eq!(f.borrow().reset_log.last(), Some(&false));
    assert_eq!(block_on(d.start_rx_continuous()), Err(Error::NotProbed));
    block_on(d.probe()).unwrap();
    assert_eq!(f.borrow().reset_log.last(), Some(&true));
    assert_eq!(
        block_on(d.start_rx_continuous()),
        Err(Error::NotInitialized)
    );
    // Not probed: refused.
    let f2 = Fake::lr2021();
    let mut d2 = dut(&f2);
    assert!(matches!(
        block_on(LoRaChip::sleep(&mut d2)),
        Err(Error::NotProbed)
    ));
}

#[test]
fn release_returns_parts() {
    let f = Fake::lr2021();
    let d = dut(&f);
    let (_spi, pins, _delay) = d.release();
    let _ = (pins.busy, pins.irq, pins.reset);
}

#[test]
fn check_wants_the_chip_in_rx() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Good), "standby");
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Good));
    assert_eq!(f.borrow().seq(), [Frame::Status], "one bare read");
    f.borrow_mut().mode = CHIP_MODE_STBY_RC;
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Reset));
    for silent in [0x00, 0xFF] {
        f.borrow_mut().mode = silent;
        assert_eq!(block_on(d.check()), Ok(ChipHealth::NoAnswer));
    }
}

/// By the cause of its last start, in any mode, and also when it receives again.
#[test]
fn check_sees_a_reset_chip_in_every_mode() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    for mode in 1..=5 {
        for (cause, want) in [
            (0, ChipHealth::Good),
            (RESET_POWER, ChipHealth::Reset),
            (RESET_PIN, ChipHealth::Reset),
            // Wake-ups from sleep.
            (5, ChipHealth::Good),
            (6, ChipHealth::Good),
        ] {
            f.borrow_mut().mode = mode;
            f.borrow_mut().cause = cause;
            assert_eq!(block_on(d.check()), Ok(want), "mode {mode}, cause {cause}");
        }
    }
}

/// No CAD and no transmit starts, and the error says why.
#[test]
fn a_reset_chip_is_never_told_to_transmit() {
    let p = cad_params_for(&modem());
    for how in 0..3 {
        let f = Fake::lr2021();
        let mut d = ready(&f);
        f.borrow_mut().cause = RESET_POWER;
        let e = match how {
            0 => block_on(d.start_tx(&[1, 2, 3])).unwrap_err(),
            1 => block_on(d.cad(&p)).unwrap_err(),
            _ => block_on(d.cad_then_tx(&p, &[1, 2, 3])).unwrap_err(),
        };
        assert_eq!(e, Error::SettingsLost);
        assert_eq!(<Dut as LoRaChip>::error_health(&e), ChipHealth::Reset);
        assert_eq!(f.borrow().count(SET_TX) + f.borrow().count(SET_LORA_CAD), 0);
    }
}

/// Told while it takes the sleep command, because its wake names another cause.
#[test]
fn a_recalibration_finds_a_reset_chip() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    f.borrow_mut().cause = RESET_POWER;
    assert_eq!(block_on(d.recalibrate()), Err(Error::SettingsLost));
    assert_eq!(f.borrow().count(CALIBRATE), 0);
}

/// A chip that lost the patch differs from one that does not take it, which runs unpatched.
#[test]
fn a_reset_while_the_patch_is_loaded_fails_the_init() {
    for (dip, want) in [(true, Err(Error::SettingsLost)), (false, Ok(()))] {
        let f = Fake::lr2021();
        f.borrow_mut().pram_takes = false;
        f.borrow_mut().dip_in_patch = dip;
        let mut d = dut(&f);
        block_on(d.probe()).unwrap();
        assert_eq!(block_on(d.init(&HW)), want);
        assert_eq!(d.pram_version(), None);
    }
}

#[test]
fn an_rx_entry_that_does_not_take_is_repeated_once_then_an_error() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    f.borrow_mut().rx_entry_fails = 1;
    block_on(d.start_rx_continuous()).unwrap();
    assert_eq!((f.borrow().count(SET_RX), d.mode()), (2, Mode::Rx));
    f.borrow_mut().rx_entry_fails = 2;
    assert_eq!(block_on(d.start_rx_continuous()), Err(Error::NotReceiving));
    // In standby, but not because the driver put it there.
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Reset));
}

#[test]
fn all_ones_irq_is_not_an_event() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().irq = u32::MAX;
    assert_eq!(block_on(d.take_irq()), Ok(Irq::empty()));
}

#[test]
fn start_tx_from_rx_goes_through_standby_without_a_cad() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    assert_eq!([4, 8, 16].map(|n| d.cad_base_peak(n)), [54; 3]);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().log.clear();
    block_on(d.start_tx(&[1, 2, 3])).unwrap();
    assert_eq!(d.mode(), Mode::Tx);
    let ops = f.borrow().ops();
    let standby = ops.iter().position(|&o| o == SET_STANDBY).unwrap();
    let write = ops.iter().position(|&o| o == WRITE_TX_FIFO).unwrap();
    let tx = ops.iter().position(|&o| o == SET_TX).unwrap();
    assert!(standby < write && write < tx);
    assert_eq!(f.borrow().count(SET_LORA_CAD), 0);
}

/// Semtech's driver is the only word for it that GetStatus clears the cause. Where it does not, the
/// chip must work without it: a reset is then seen by the mode alone.
#[test]
fn a_cause_that_does_not_clear_is_ignored_until_the_next_init() {
    let f = Fake::lr2021();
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
            f.borrow_mut().cause = RESET_POWER;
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
    f.borrow_mut().cause = RESET_POWER;
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Reset));
}

/// It takes the settings and says that it receives, but runs without what `init` set.
#[test]
fn a_reset_chip_is_neither_configured_nor_receiving() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    f.borrow_mut().cause = RESET_POWER;
    let e = block_on(d.start_rx_continuous()).unwrap_err();
    assert_eq!(e, Error::SettingsLost);
    assert_eq!(<Dut as LoRaChip>::error_health(&e), ChipHealth::Reset);
    assert_eq!(block_on(d.configure(&modem())), Err(Error::SettingsLost));
    assert_eq!(block_on(d.start_rx_continuous()), Err(Error::NotConfigured));
}

/// A chip that hangs, or that a restart did not find, draws no power while the node is off.
#[test]
fn sleep_holds_a_dead_chip_in_reset() {
    let f = Fake::lr2021();
    let mut d = ready(&f);
    f.borrow_mut().busy_stuck = true;
    assert_eq!(block_on(LoRaChip::sleep(&mut d)), Err(Error::BusyTimeout));
    assert_eq!(f.borrow().reset_log.last(), Some(&false));

    let f = Fake::lr2021();
    let mut d = ready(&f);
    f.borrow_mut().absent = Some(0xFF);
    assert!(block_on(d.probe()).is_err());
    assert_eq!(f.borrow().reset_log.last(), Some(&true));
    assert_eq!(block_on(LoRaChip::sleep(&mut d)), Err(Error::NotProbed));
    assert_eq!(f.borrow().reset_log.last(), Some(&false));
}

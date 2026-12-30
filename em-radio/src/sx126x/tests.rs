//! Driver tests against a register-level fake SX126x.

extern crate std;

use std::cell::RefCell;
use std::collections::HashMap;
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

/// One entry of [`Fake::events`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ev {
    Spi(Vec<u8>),
    Pin(&'static str, bool),
}

#[derive(Default)]
struct Fake {
    log: Vec<Vec<u8>>,
    /// SPI transactions and RF line levels in one order.
    events: Vec<Ev>,
    regs: HashMap<u16, u8>,
    status: u8,
    /// MISO held at this byte, whatever is asked: the chip still takes commands and raises DIO1.
    silent: Option<u8>,
    irq: u16,
    /// What GetPacketType reads: GFSK after a reset.
    packet_type: u8,
    rx_len: u8,
    rx_offset: u8,
    pkt: [u8; 3],
    /// Status bytes for the next packet/buffer-status reads, then `GOOD_STATUS`.
    status_q: Vec<u8>,
    /// Packet status for the next reads of GetPacketStatus, then `pkt`.
    pkt_q: Vec<[u8; 3]>,
    buffer: Vec<u8>,
    device_errors: u16,
    device_errors_after_cal: u16,
    rssi_raw: u8,
    busy_stuck: bool,
    /// BUSY level: high while the chip sleeps. Cleared by a bare NSS edge, and by waiting unless
    /// the chip sleeps in its cycle, for longer than any wait here.
    busy_high: bool,
    /// The next SPI transaction finds the chip asleep: its NSS edge aborts duty cycle (status
    /// STBY_RC) and BUSY rises for the wake.
    sleep_race: bool,
    /// The chip is cycling on its own (SetRxDutyCycle issued, nothing stopped it since): it may
    /// sleep at any moment, so a BUSY wait while this is set would stall to the next RX window.
    dc_running: bool,
    /// BUSY waits made while `dc_running`.
    stalls: u32,
    /// The next 3-byte GetIrqStatus answers this status byte with raw IRQ 0xFFFF (a waking chip).
    garbage_status: Option<u8>,
    /// The last SetRxTxFallbackMode argument: where the chip lands after an RX ends by itself.
    fallback: u8,
    cad_result: Option<bool>,
    /// Raised on SetCad in place of CAD_DONE (a DIO1 edge with no result).
    cad_stray_irq: u16,
    /// The exit mode of the last SetCadParams.
    cad_exit: u8,
    /// Once these opcodes have gone out in this order, the next BUSY wait never ends (one time).
    stall_after: Vec<u8>,
    stall_next: bool,
    reset_log: Vec<bool>,
    rx_en_log: Vec<bool>,
    /// Levels written to the FEM's receive-path select (`lna_bypass`).
    lna_log: Vec<bool>,
}

/// Opcodes that only read: the set allowed before identification.
const READ_ONLY_OPCODES: [u8; 9] = [
    READ_REGISTER,
    READ_BUFFER,
    GET_STATUS,
    GET_IRQ_STATUS,
    GET_RSSI_INST,
    GET_RX_BUFFER_STATUS,
    GET_PACKET_STATUS,
    GET_DEVICE_ERRORS,
    GET_PACKET_TYPE,
];

/// STBY_RC (2) with "data available" (2).
const GOOD_STATUS: u8 = 0x24;

/// Transmitting (6).
const STATUS_TX: u8 = 0x62;

type Shared = Rc<RefCell<Fake>>;

impl Fake {
    fn sx1262() -> Shared {
        let mut f = Fake {
            status: 0x22, // STBY_RC
            buffer: std::vec![0u8; 256],
            ..Default::default()
        };
        for (i, b) in b"SX1261 V2D 2D02\0".iter().enumerate() {
            f.regs.insert(REG_VERSION_STRING + i as u16, *b);
        }
        f.regs.insert(REG_LORA_RX_HEADER_CRC, LORA_RX_HEADER_CRC_ON);
        Rc::new(RefCell::new(f))
    }

    fn next_status(&mut self) -> u8 {
        if self.status_q.is_empty() {
            GOOD_STATUS
        } else {
            self.status_q.remove(0)
        }
    }

    fn respond(&mut self, w: &[u8], buf: &mut [u8]) {
        match w[0] {
            GET_STATUS => buf[0] = self.status,
            GET_PACKET_TYPE => buf.copy_from_slice(&[self.status, self.packet_type]),
            READ_REGISTER => {
                let addr = u16::from_be_bytes([w[1], w[2]]);
                for (i, b) in buf.iter_mut().enumerate() {
                    *b = *self.regs.get(&(addr + i as u16)).unwrap_or(&0);
                }
            }
            GET_IRQ_STATUS if buf.len() == 3 => {
                if let Some(g) = self.garbage_status.take() {
                    buf.copy_from_slice(&[g, 0xFF, 0xFF]);
                    return;
                }
                buf[0] = self.status;
                buf[1..].copy_from_slice(&self.irq.to_be_bytes());
            }
            GET_IRQ_STATUS => buf.copy_from_slice(&self.irq.to_be_bytes()),
            GET_RX_BUFFER_STATUS => {
                buf[0] = self.next_status();
                buf[1..].copy_from_slice(&[self.rx_len, self.rx_offset]);
            }
            GET_PACKET_STATUS => {
                buf[0] = self.next_status();
                let pkt = if self.pkt_q.is_empty() {
                    self.pkt
                } else {
                    self.pkt_q.remove(0)
                };
                buf[1..].copy_from_slice(&pkt);
            }
            GET_DEVICE_ERRORS => buf.copy_from_slice(&self.device_errors.to_be_bytes()),
            GET_RSSI_INST => buf[0] = self.rssi_raw,
            READ_BUFFER => {
                let off = usize::from(w[1]);
                buf.copy_from_slice(&self.buffer[off..off + buf.len()]);
            }
            op => panic!("read for unexpected opcode {op:#04x}"),
        }
    }

    fn apply(&mut self, w: &[u8]) {
        if w == [GET_STATUS, 0x00] || w[0] == SET_STANDBY || w[0] == SET_SLEEP || w[0] == SET_RX {
            self.dc_running = false;
        }
        if w == [SET_STANDBY, STANDBY_RC] {
            self.busy_high = false;
        }
        if w == [GET_STATUS, 0x00] && self.busy_high {
            // Bare NSS edge: wakes a sleeping chip into STBY_RC.
            self.busy_high = false;
            self.status = 0x22;
        }
        match w[0] {
            SET_STANDBY if w[1] == STANDBY_XOSC => self.status = 0x32,
            SET_STANDBY => self.status = 0x22,
            SET_RX => self.status = 0x52,
            SET_CAD_PARAMS => self.cad_exit = w[4],
            SET_PACKET_TYPE => self.packet_type = w[1],
            // As measured on an SX1262 (0x38) and as the datasheet has it for the SX1261.
            SET_PA_CONFIG => {
                let ocp = if w[3] == 0x01 { OCP_SX1261 } else { OCP_SX1262 };
                self.regs.insert(REG_OCP, ocp);
            }
            SET_TX => self.status = STATUS_TX,
            SET_RX_TX_FALLBACK_MODE => self.fallback = w[1],
            SET_RX_DUTY_CYCLE => {
                self.status = 0x52;
                self.dc_running = true;
            }
            WRITE_REGISTER => {
                let addr = u16::from_be_bytes([w[1], w[2]]);
                for (i, b) in w[3..].iter().enumerate() {
                    self.regs.insert(addr + i as u16, *b);
                }
            }
            CLEAR_IRQ_STATUS => self.irq &= !u16::from_be_bytes([w[1], w[2]]),
            CLEAR_DEVICE_ERRORS => self.device_errors = 0,
            CALIBRATE => self.device_errors |= self.device_errors_after_cal,
            WRITE_BUFFER => {
                let off = usize::from(w[1]);
                self.buffer[off..off + w.len() - 2].copy_from_slice(&w[2..]);
            }
            SET_CAD => {
                self.irq |= self.cad_stray_irq;
                if let Some(det) = self.cad_result {
                    self.irq |= IRQ_CAD_DONE | if det { IRQ_CAD_DETECTED } else { 0 };
                    if !det && self.cad_exit == CAD_LBT {
                        self.status = STATUS_TX;
                    }
                }
            }
            _ => {}
        }
        if self.stall_after.first() == Some(&w[0]) {
            self.stall_after.remove(0);
            self.stall_next = self.stall_after.is_empty();
        }
    }

    /// The status byte of a chip whose RX just ended by itself (RX_DONE, CRC_ERR or TIMEOUT): the
    /// configured fallback mode (bits 6:4) with command status 2, data available.
    fn status_after_rx_ends(&self) -> u8 {
        self.fallback | 0x04
    }

    fn opcodes(&self) -> Vec<u8> {
        self.log.iter().map(|w| w[0]).collect()
    }

    fn find(&self, op: u8) -> Option<Vec<u8>> {
        self.log.iter().rev().find(|w| w[0] == op).cloned()
    }

    fn reg(&self, addr: u16) -> u8 {
        *self.regs.get(&addr).unwrap_or(&0)
    }
}

struct Spi(Shared);

impl spi::ErrorType for Spi {
    type Error = Infallible;
}

impl SpiDevice for Spi {
    async fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), Infallible> {
        let mut f = self.0.borrow_mut();
        if core::mem::take(&mut f.sleep_race) {
            f.status = 0x22;
            f.busy_high = true;
            f.dc_running = false;
        }
        let mut w = Vec::new();
        for op in ops.iter_mut() {
            match op {
                Operation::Write(b) => w.extend_from_slice(b),
                Operation::Read(buf) => {
                    f.respond(&w, buf);
                    if let Some(b) = f.silent {
                        buf.fill(b);
                    }
                }
                Operation::TransferInPlace(b) => {
                    w.extend_from_slice(b);
                    // The status byte comes out behind the opcode.
                    let status = f.silent.unwrap_or(f.status);
                    b.fill(status);
                }
                Operation::DelayNs(_) => {}
                _ => panic!("unexpected SPI operation"),
            }
        }
        f.apply(&w);
        f.events.push(Ev::Spi(w.clone()));
        f.log.push(w);
        Ok(())
    }
}

struct Busy(Shared);
struct Dio1(Shared);
struct Out(Shared, bool);
struct NoDelay;

impl ErrorType for Busy {
    type Error = Infallible;
}
impl ErrorType for Dio1 {
    type Error = Infallible;
}
impl ErrorType for Out {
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
        let stalled = core::mem::take(&mut self.0.borrow_mut().stall_next);
        let forever = {
            let f = self.0.borrow();
            stalled || f.busy_stuck || (f.busy_high && f.dc_running)
        };
        if forever {
            pending().await
        } else {
            // The chip finishes waking while we wait.
            let mut f = self.0.borrow_mut();
            f.busy_high = false;
            if f.dc_running {
                f.stalls += 1;
            }
            drop(f);
            Ok(())
        }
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

impl embedded_hal::digital::InputPin for Busy {
    fn is_high(&mut self) -> Result<bool, Infallible> {
        let f = self.0.borrow();
        Ok(f.busy_high || f.busy_stuck)
    }
    fn is_low(&mut self) -> Result<bool, Infallible> {
        self.is_high().map(|h| !h)
    }
}

impl Wait for Dio1 {
    async fn wait_for_high(&mut self) -> Result<(), Infallible> {
        if self.0.borrow().irq & DIO1_MASK != 0 {
            Ok(())
        } else {
            pending().await
        }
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

impl OutputPin for Out {
    fn set_low(&mut self) -> Result<(), Infallible> {
        self.log(false);
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Infallible> {
        self.log(true);
        Ok(())
    }
}

impl Out {
    fn log(&self, v: bool) {
        let mut f = self.0.borrow_mut();
        if self.1 {
            f.reset_log.push(v);
        } else {
            f.rx_en_log.push(v);
            f.events.push(Ev::Pin("rx_en", v));
        }
    }
}

impl DelayNs for NoDelay {
    async fn delay_ns(&mut self, _ns: u32) {}
}

type Dut = Sx126x<Spi, Busy, Dio1, Out, Out, NoPin, NoDelay>;

fn dut(f: &Shared) -> Dut {
    dut_for(f, LoraChipKind::Sx1262)
}

fn dut_for(f: &Shared, kind: LoraChipKind) -> Dut {
    Sx126x::new(
        Spi(f.clone()),
        Sx126xPins {
            busy: Busy(f.clone()),
            dio1: Dio1(f.clone()),
            reset: Out(f.clone(), true),
            rx_en: Some(Out(f.clone(), false)),
            tx_en: None,
            lna_bypass: None,
        },
        NoDelay,
        kind,
    )
}

/// A named RF line; the FEM's receive-path select (`"lna"`) also logs to `lna_log`.
struct Line(Shared, &'static str);

impl embedded_hal::digital::ErrorType for Line {
    type Error = Infallible;
}

impl Line {
    fn log(&self, v: bool) {
        let mut f = self.0.borrow_mut();
        if self.1 == "lna" {
            f.lna_log.push(v);
        }
        f.events.push(Ev::Pin(self.1, v));
    }
}

impl OutputPin for Line {
    fn set_low(&mut self) -> Result<(), Infallible> {
        self.log(false);
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Infallible> {
        self.log(true);
        Ok(())
    }
}

/// A board with an FEM receive-path select (the Heltec T096's CTX) and no RX/TX enables.
type FemDut = Sx126x<Spi, Busy, Dio1, Out, NoPin, Line, NoDelay>;

fn fem_ready(f: &Shared) -> FemDut {
    let mut d = Sx126x::new(
        Spi(f.clone()),
        Sx126xPins {
            busy: Busy(f.clone()),
            dio1: Dio1(f.clone()),
            reset: Out(f.clone(), true),
            rx_en: None,
            tx_en: None,
            lna_bypass: Some(Line(f.clone(), "lna")),
        },
        NoDelay,
        LoraChipKind::Sx1262,
    );
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    block_on(d.configure(&modem())).unwrap();
    f.borrow_mut().lna_log.clear();
    d
}

/// The level last written to the FEM's receive-path select.
fn lna(f: &Shared) -> Option<bool> {
    f.borrow().lna_log.last().copied()
}

const HW: LoraHwCaps = LoraHwCaps {
    chip: LoraChipKind::Sx1262,
    tcxo: Some(Tcxo {
        mv: 1800,
        startup_us: 5000,
    }),
    dio2_rf_switch: true,
    rx_tx_enable_pins: true,
    max_power_dbm: 22,
    regulator_dcdc: true,
    pa_mode: PaMode::Table,
};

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

fn ready(f: &Shared) -> Dut {
    let mut d = dut(f);
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    block_on(d.configure(&modem())).unwrap();
    f.borrow_mut().log.clear();
    d
}

#[test]
fn probe_identifies_without_writing() {
    let f = Fake::sx1262();
    let mut d = dut(&f);
    let info = block_on(d.probe()).unwrap();
    assert_eq!(
        info,
        ChipInfo {
            kind: LoraChipKind::Sx1262,
            version: 0x2D02
        }
    );
    assert_eq!(f.borrow().reset_log, [false, true]);
    for op in f.borrow().opcodes() {
        assert!(
            READ_ONLY_OPCODES.contains(&op),
            "write opcode {op:#04x} during probe"
        );
    }
    assert_eq!(d.mode(), Mode::Standby);
    assert_eq!(d.info(), Some(info));
}

#[test]
fn probe_rejects_absent_chip_without_writing() {
    for (status, fill) in [(0x00u8, 0x00u8), (0xFF, 0xFF), (0x22, 0x00)] {
        let f = Fake::sx1262();
        f.borrow_mut().status = status;
        for i in 0..16 {
            f.borrow_mut().regs.insert(REG_VERSION_STRING + i, fill);
        }
        let mut d = dut(&f);
        let err = block_on(d.probe()).unwrap_err();
        assert!(matches!(err, Error::NotFound { .. }), "{err:?}");
        for op in f.borrow().opcodes() {
            assert!(READ_ONLY_OPCODES.contains(&op));
        }
        // Nothing else is allowed to talk to it afterwards.
        f.borrow_mut().log.clear();
        assert_eq!(block_on(d.init(&HW)), Err(Error::NotProbed));
        assert_eq!(block_on(d.standby()), Err(Error::NotProbed));
        assert_eq!(block_on(d.take_irq()), Err(Error::NotProbed));
        assert!(f.borrow().log.is_empty());
    }
}

#[test]
fn probe_rejects_bad_mode_with_good_string() {
    let f = Fake::sx1262();
    f.borrow_mut().status = 0x70;
    let mut d = dut(&f);
    assert!(matches!(
        block_on(d.probe()),
        Err(Error::NotFound { status: 0x70, .. })
    ));
}

#[test]
fn probe_unsupported_kind() {
    let f = Fake::sx1262();
    let mut d = Sx126x::new(
        Spi(f.clone()),
        Sx126xPins::<_, _, _, NoPin, NoPin> {
            busy: Busy(f.clone()),
            dio1: Dio1(f.clone()),
            reset: Out(f.clone(), true),
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        },
        NoDelay,
        LoraChipKind::Lr2021,
    );
    assert_eq!(
        block_on(d.probe()),
        Err(Error::Unsupported(LoraChipKind::Lr2021))
    );
    assert!(f.borrow().log.is_empty());
    assert!(f.borrow().reset_log.is_empty());
}

#[test]
fn probe_unsupported_kind_lr1110() {
    let f = Fake::sx1262();
    let mut d = Sx126x::new(
        Spi(f.clone()),
        Sx126xPins::<_, _, _, NoPin, NoPin> {
            busy: Busy(f.clone()),
            dio1: Dio1(f.clone()),
            reset: Out(f.clone(), true),
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        },
        NoDelay,
        LoraChipKind::Lr1110,
    );
    assert_eq!(
        block_on(d.probe()),
        Err(Error::Unsupported(LoraChipKind::Lr1110))
    );
    assert!(f.borrow().log.is_empty());
    assert!(f.borrow().reset_log.is_empty());
}

#[test]
fn busy_stuck_times_out() {
    let f = Fake::sx1262();
    f.borrow_mut().busy_stuck = true;
    let mut d = dut(&f);
    assert_eq!(block_on(d.probe()), Err(Error::BusyTimeout));
    assert!(f.borrow().log.is_empty());
}

#[test]
fn init_sequence() {
    let f = Fake::sx1262();
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    f.borrow_mut().device_errors = ERR_XOSC_START; // set at POR on TCXO boards
    block_on(d.init(&HW)).unwrap();
    let fk = f.borrow();
    let ops = fk.opcodes();
    let pos = |op| ops.iter().position(|&o| o == op).unwrap();
    assert!(pos(SET_STANDBY) < pos(SET_REGULATOR_MODE));
    assert!(pos(CLEAR_DEVICE_ERRORS) < pos(SET_DIO3_AS_TCXO_CTRL));
    assert!(pos(SET_DIO3_AS_TCXO_CTRL) < pos(CALIBRATE));
    assert_eq!(
        fk.find(SET_REGULATOR_MODE).unwrap(),
        [SET_REGULATOR_MODE, REGULATOR_DCDC]
    );
    // 1.8 V, 5000 µs = 320 steps.
    assert_eq!(
        fk.find(SET_DIO3_AS_TCXO_CTRL).unwrap(),
        [SET_DIO3_AS_TCXO_CTRL, 0x02, 0x00, 0x01, 0x40]
    );
    assert_eq!(
        fk.find(SET_DIO2_AS_RF_SWITCH_CTRL).unwrap(),
        [SET_DIO2_AS_RF_SWITCH_CTRL, 1]
    );
    assert_eq!(
        fk.find(SET_RX_TX_FALLBACK_MODE).unwrap(),
        [SET_RX_TX_FALLBACK_MODE, FALLBACK_FS]
    );
    let irq = fk.find(SET_DIO_IRQ_PARAMS).unwrap();
    assert_eq!(u16::from_be_bytes([irq[1], irq[2]]), IRQ_MASK);
    assert_eq!(u16::from_be_bytes([irq[3], irq[4]]), DIO1_MASK);
    assert_eq!(DIO1_MASK & (IRQ_PREAMBLE_DETECTED | IRQ_HEADER_ERR), 0);
    assert_eq!(fk.reg(REG_OCP), OCP_SX1262);
    // Retention list, full: 0x08AC, 0x0889, the strong-signal register (SX1262 only) and OCP.
    assert_eq!(fk.reg(REG_RETENTION_LIST), 4);
    assert_eq!(
        (1..=8)
            .map(|i| fk.reg(REG_RETENTION_LIST + i))
            .collect::<Vec<_>>(),
        [
            0x08,
            0xAC,
            0x08,
            0x89,
            STRONG_SIGNAL[0],
            STRONG_SIGNAL[1],
            0x08,
            0xE7
        ]
    );
}

/// The list is written whole, whatever the chip reads as, so a misread cannot end up in it.
#[test]
fn a_wrong_retention_list_is_replaced_at_init_and_by_an_agc_reset() {
    for count in [0, 2, 4, 5, 0xFF] {
        let f = Fake::sx1262();
        let mut d = dut(&f);
        block_on(d.probe()).unwrap();
        for agc_reset in [false, true] {
            for i in 0..9 {
                let v = if i == 0 { count } else { 0x55 };
                f.borrow_mut().regs.insert(REG_RETENTION_LIST + i, v);
            }
            if agc_reset {
                block_on(d.agc_reset()).unwrap();
            } else {
                block_on(d.init(&HW)).unwrap();
            }
            assert_eq!(
                (0..9)
                    .map(|i| f.borrow().reg(REG_RETENTION_LIST + i))
                    .collect::<Vec<_>>(),
                [
                    4,
                    0x08,
                    0xAC,
                    0x08,
                    0x89,
                    STRONG_SIGNAL[0],
                    STRONG_SIGNAL[1],
                    0x08,
                    0xE7
                ],
                "count {count}, AGC reset {agc_reset}"
            );
        }
    }
}

/// The address of the strong-signal register, as it goes over SPI.
const STRONG_SIGNAL: [u8; 2] = REG_RX_STRONG_SIGNAL.to_be_bytes();

/// The accesses to it in the SPI log, in order: `true` for a write.
fn strong_signal_accesses(fk: &Fake) -> Vec<(bool, Vec<u8>)> {
    fk.log
        .iter()
        .filter(|w| (w[0] == READ_REGISTER || w[0] == WRITE_REGISTER) && w[1..3] == STRONG_SIGNAL)
        .map(|w| (w[0] == WRITE_REGISTER, w[3..].to_vec()))
        .collect()
}

/// Whether `acc` is the fix applied once to a register that held `was`, and it now holds `now`.
/// 0x08A3 is cleared without a read.
#[cfg(not(feature = "rx-fix-8b5"))]
fn is_one_fix(acc: &[(bool, Vec<u8>)], _was: u8, now: u8) -> bool {
    now == 0 && *acc == [(true, std::vec![0x00])]
}

/// The bench setting: bit 0 of 0x08B5 is set and the others are kept.
#[cfg(feature = "rx-fix-8b5")]
fn is_one_fix(acc: &[(bool, Vec<u8>)], was: u8, now: u8) -> bool {
    now == was | 1 && acc.len() == 2 && !acc[0].0 && acc[1] == (true, std::vec![now])
}

/// The addresses are the point of the change, so they are spelled out here.
#[test]
fn the_strong_signal_fix_is_the_one_of_the_build() {
    let want = if cfg!(feature = "rx-fix-8b5") {
        0x08B5
    } else {
        0x08A3
    };
    assert_eq!(REG_RX_STRONG_SIGNAL, want);
}

#[test]
fn init_applies_the_strong_signal_fix() {
    let f = Fake::sx1262();
    f.borrow_mut().regs.insert(REG_RX_STRONG_SIGNAL, 0x20);
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    let fk = f.borrow();
    // The retention list entry is a write to 0x029F, not to the register.
    let acc = strong_signal_accesses(&fk);
    assert!(
        is_one_fix(&acc, 0x20, fk.reg(REG_RX_STRONG_SIGNAL)),
        "{acc:?}"
    );
}

#[test]
fn configure_applies_the_strong_signal_fix_last() {
    let f = Fake::sx1262();
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    // Something changed it since init (a cold chip, a calibration).
    f.borrow_mut().regs.insert(REG_RX_STRONG_SIGNAL, 0x20);
    f.borrow_mut().log.clear();
    block_on(d.configure(&modem())).unwrap();
    let fk = f.borrow();
    let acc = strong_signal_accesses(&fk);
    assert!(
        is_one_fix(&acc, 0x20, fk.reg(REG_RX_STRONG_SIGNAL)),
        "{acc:?}"
    );
    // After the RX gain, so before the sleep that follows configuration.
    let last_write = fk.log.iter().rposition(|w| w[0] == WRITE_REGISTER).unwrap();
    assert_eq!(fk.log[last_write][1..3], STRONG_SIGNAL);
}

/// What a calibration may reset, put to other values, is back after the AGC reset and after the
/// recalibration for temperature.
#[test]
fn a_calibration_is_followed_by_the_registers_it_may_reset() {
    for agc_reset in [true, false] {
        let f = Fake::sx1262();
        let mut d = ready(&f);
        let kept: Vec<u16> = [
            REG_AGC_RSSI_MEAS_CAL_H,
            REG_AGC_RSSI_MEAS_CAL_L,
            REG_AGC_GFORST_POWTHR,
            REG_AGC_GAIN_TUNE_1_2,
            REG_AGC_GAIN_TUNE_1_2 + 1,
            REG_RX_GAIN,
        ]
        .into_iter()
        .chain((0..9).map(|i| REG_RETENTION_LIST + i))
        .collect();
        let before: Vec<u8> = kept.iter().map(|r| f.borrow().reg(*r)).collect();
        for r in &kept {
            let v = f.borrow().reg(*r);
            f.borrow_mut().regs.insert(*r, v ^ 0x15);
        }
        f.borrow_mut().regs.insert(REG_RX_STRONG_SIGNAL, 0x20);
        f.borrow_mut().log.clear();
        if agc_reset {
            block_on(d.agc_reset()).unwrap();
        } else {
            block_on(d.recalibrate()).unwrap();
        }
        let fk = f.borrow();
        let after: Vec<u8> = kept.iter().map(|r| fk.reg(*r)).collect();
        assert_eq!(after, before, "AGC reset {agc_reset}");
        let acc = strong_signal_accesses(&fk);
        assert!(
            is_one_fix(&acc, 0x20, fk.reg(REG_RX_STRONG_SIGNAL)),
            "{acc:?}"
        );
        // Behind both calibrations.
        let image = fk.log.iter().rposition(|w| w[0] == CALIBRATE_IMAGE);
        let fix = fk
            .log
            .iter()
            .position(|w| w[0] == WRITE_REGISTER && w[1..3] == STRONG_SIGNAL);
        assert!(image.unwrap() < fix.unwrap());
        assert!(fk.find(SET_DIO2_AS_RF_SWITCH_CTRL).is_some());
    }
}

/// Only the 64 kHz oscillator and the image, from STDBY_RC, with no sleep and the RF path off.
#[test]
fn recalibrate_sequence() {
    let f = Fake::sx1262();
    let mut d = dut(&f);
    assert_eq!(block_on(d.recalibrate()), Err(Error::NotProbed));
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().log.clear();
    block_on(d.recalibrate()).unwrap();
    {
        let fk = f.borrow();
        assert_eq!(fk.log[0], [SET_STANDBY, STANDBY_RC]);
        assert_eq!(fk.log[1], [CALIBRATE, CALIBRATE_RC64K]);
        let band = tables::image_cal_band(modem().freq_hz);
        assert_eq!(
            fk.find(CALIBRATE_IMAGE).unwrap(),
            [CALIBRATE_IMAGE, band[0], band[1]]
        );
        let ops = fk.opcodes();
        assert!(!ops.contains(&SET_SLEEP));
        assert_eq!(ops.iter().filter(|o| **o == CALIBRATE).count(), 1);
        assert_eq!(fk.rx_en_log.last(), Some(&false));
    }
    assert_eq!(d.mode(), Mode::Standby);
    // The configuration still stands: RX starts without another.
    assert_eq!(d.config(), Some(&modem()));
    block_on(d.start_rx_continuous()).unwrap();
}

#[test]
fn a_recalibration_finds_a_reset_or_silent_chip() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    f.borrow_mut().packet_type = PACKET_TYPE_GFSK;
    assert_eq!(
        block_on(d.recalibrate()),
        Err(Error::SettingsLost(PACKET_TYPE_GFSK))
    );
    let mut d = ready(&f);
    f.borrow_mut().silent = Some(0xFF);
    assert_eq!(block_on(d.recalibrate()), Err(Error::NoAnswer(0xFF)));
}

#[test]
fn other_chips_leave_the_strong_signal_register_alone() {
    for chip in [LoraChipKind::Sx1261, LoraChipKind::Sx1268] {
        let f = Fake::sx1262();
        f.borrow_mut().regs.insert(REG_RX_STRONG_SIGNAL, 0x20);
        let mut d = dut_for(&f, chip);
        let hw = LoraHwCaps { chip, ..HW };
        block_on(d.probe()).unwrap();
        block_on(d.init(&hw)).unwrap();
        block_on(d.agc_reset()).unwrap();
        let fk = f.borrow();
        assert!(strong_signal_accesses(&fk).is_empty());
        // 0x08AC, 0x0889 and OCP.
        assert_eq!(
            (0..7)
                .map(|i| fk.reg(REG_RETENTION_LIST + i))
                .collect::<Vec<_>>(),
            [3, 0x08, 0xAC, 0x08, 0x89, 0x08, 0xE7],
            "{chip:?}"
        );
    }
}

#[test]
fn init_errors() {
    let f = Fake::sx1262();
    let mut d = dut(&f);
    assert_eq!(block_on(d.init(&HW)), Err(Error::NotProbed));
    block_on(d.probe()).unwrap();
    let wrong = LoraHwCaps {
        chip: LoraChipKind::Sx1268,
        ..HW
    };
    assert_eq!(
        block_on(d.init(&wrong)),
        Err(Error::WrongChip {
            expected: LoraChipKind::Sx1262,
            board: LoraChipKind::Sx1268
        })
    );
    let bad_tcxo = LoraHwCaps {
        tcxo: Some(Tcxo {
            mv: 1900,
            startup_us: 5000,
        }),
        ..HW
    };
    assert_eq!(
        block_on(d.init(&bad_tcxo)),
        Err(Error::InvalidConfig(ConfigError::TcxoVoltage))
    );
    f.borrow_mut().device_errors_after_cal = ERR_XOSC_START;
    assert_eq!(
        block_on(d.init(&HW)),
        Err(Error::OscillatorFailed(ERR_XOSC_START))
    );
    // A failed init leaves the driver uninitialised.
    assert_eq!(block_on(d.configure(&modem())), Err(Error::NotInitialized));
}

#[test]
fn init_without_tcxo_or_dio2() {
    let f = Fake::sx1262();
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    let hw = LoraHwCaps {
        tcxo: None,
        dio2_rf_switch: false,
        regulator_dcdc: false,
        pa_mode: PaMode::Table,
        ..HW
    };
    block_on(d.init(&hw)).unwrap();
    let fk = f.borrow();
    assert!(fk.find(SET_DIO3_AS_TCXO_CTRL).is_none());
    assert!(fk.find(SET_DIO2_AS_RF_SWITCH_CTRL).is_none());
    assert_eq!(
        fk.find(SET_REGULATOR_MODE).unwrap(),
        [SET_REGULATOR_MODE, REGULATOR_LDO]
    );
}

#[test]
fn configure_programs_modem() {
    let f2 = Fake::sx1262();
    let mut d = dut(&f2);
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    f2.borrow_mut().log.clear();
    block_on(d.configure(&modem())).unwrap();
    let fk = f2.borrow();
    assert_eq!(
        fk.find(CALIBRATE_IMAGE).unwrap(),
        [CALIBRATE_IMAGE, 0xD7, 0xDB]
    );
    let mut freq = std::vec![SET_RF_FREQUENCY];
    freq.extend_from_slice(&911_860_563u32.to_be_bytes());
    assert_eq!(fk.find(SET_RF_FREQUENCY).unwrap(), freq);
    assert_eq!(
        fk.find(SET_MODULATION_PARAMS).unwrap(),
        [SET_MODULATION_PARAMS, 8, 0x03, 1, 0]
    );
    assert_eq!(
        fk.find(SET_PACKET_PARAMS).unwrap(),
        [SET_PACKET_PARAMS, 0, 32, 0x00, 0xFF, 0x01, 0x00]
    );
    assert_eq!(fk.reg(REG_LORA_SYNC_WORD_MSB), 0x14);
    assert_eq!(fk.reg(REG_LORA_SYNC_WORD_MSB + 1), 0x24);
    assert_eq!(fk.reg(REG_IQ_POLARITY) & 0x04, 0x04);
    assert_eq!(fk.reg(REG_TX_MODULATION) & 0x04, 0x04);
    assert_eq!(fk.reg(REG_RX_GAIN), 0x96);
    assert_eq!(fk.find(SET_PA_CONFIG).unwrap(), [SET_PA_CONFIG, 4, 7, 0, 1]);
    assert_eq!(
        fk.find(SET_TX_PARAMS).unwrap(),
        [SET_TX_PARAMS, 22, RAMP_800_US]
    );
    assert_eq!(d.config(), Some(&modem()));
    assert_eq!(d.caps().cad_base_peak, 22);
    // Longer CADs take the lower peak.
    assert_eq!([4, 8, 16].map(|n| d.cad_base_peak(n)), [22, 21, 21]);
    assert!(d.caps().needs_agc_reset);
    assert!(d.caps().image_cal_on_temp);
}

#[test]
fn configure_ldro_and_bw500_workaround() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    let c = ModemConfig {
        sf: 12,
        bw_hz: 125_000,
        preamble_len: 16,
        ..modem()
    };
    block_on(d.configure(&c)).unwrap();
    assert_eq!(
        f.borrow().find(SET_MODULATION_PARAMS).unwrap(),
        [SET_MODULATION_PARAMS, 12, 0x04, 1, 1]
    );
    let c = ModemConfig {
        bw_hz: 500_000,
        ..modem()
    };
    block_on(d.configure(&c)).unwrap();
    assert_eq!(f.borrow().reg(REG_TX_MODULATION) & 0x04, 0);
}

#[test]
fn configure_low_band_uses_low_band_gain() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    let c = ModemConfig {
        freq_hz: 433_175_000,
        ..modem()
    };
    block_on(d.configure(&c)).unwrap();
    assert_eq!(f.borrow().reg(REG_RX_GAIN), (0x22 << 2) | 0x02);
    assert_eq!(f.borrow().reg(REG_AGC_GFORST_POWTHR), 0x04);
}

#[test]
fn configure_rejects_each_bad_parameter() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    let cases = [
        (
            ModemConfig {
                freq_hz: 100_000_000,
                ..modem()
            },
            ConfigError::Frequency,
        ),
        (
            ModemConfig {
                freq_hz: 1_000_000_000,
                ..modem()
            },
            ConfigError::Frequency,
        ),
        (
            ModemConfig {
                bw_hz: 62_000,
                ..modem()
            },
            ConfigError::Bandwidth,
        ),
        (
            ModemConfig { sf: 4, ..modem() },
            ConfigError::SpreadingFactor,
        ),
        (
            ModemConfig { sf: 13, ..modem() },
            ConfigError::SpreadingFactor,
        ),
        (ModemConfig { cr: 4, ..modem() }, ConfigError::CodingRate),
        (ModemConfig { cr: 9, ..modem() }, ConfigError::CodingRate),
        (
            ModemConfig {
                tx_power_dbm: 23,
                ..modem()
            },
            ConfigError::TxPower,
        ),
        (
            ModemConfig {
                tx_power_dbm: -10,
                ..modem()
            },
            ConfigError::TxPower,
        ),
        (
            ModemConfig {
                preamble_len: 0,
                ..modem()
            },
            ConfigError::Preamble,
        ),
        (
            ModemConfig {
                sf: 6,
                preamble_len: 8,
                ..modem()
            },
            ConfigError::Preamble,
        ),
    ];
    for (c, e) in cases {
        assert_eq!(
            block_on(d.configure(&c)),
            Err(Error::InvalidConfig(e)),
            "{c:?}"
        );
    }
    // Validation happens before any bus traffic.
    assert!(f.borrow().log.is_empty());
    // The previous configuration is still in force.
    assert_eq!(d.config(), Some(&modem()));
}

#[test]
fn configure_respects_board_power_cap() {
    let f = Fake::sx1262();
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
    let f = Fake::sx1262();
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    assert_eq!(block_on(d.start_rx_continuous()), Err(Error::NotConfigured));
    assert_eq!(block_on(d.start_tx(&[1])), Err(Error::NotConfigured));
    assert_eq!(
        block_on(d.cad(&cad_params_for(&modem()))),
        Err(Error::NotConfigured)
    );
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::NotConfigured));
    assert_eq!(d.caps().cad_base_peak, 0);
}

#[test]
fn continuous_rx() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED;
    block_on(d.start_rx_continuous()).unwrap();
    let fk = f.borrow();
    assert_eq!(fk.find(SET_RX).unwrap(), [SET_RX, 0xFF, 0xFF, 0xFF]);
    assert_eq!(fk.irq, 0, "stale IRQs cleared on RX start");
    assert_eq!(fk.rx_en_log.last(), Some(&true));
    // RX gain written after SetRx.
    let ops = fk.opcodes();
    let set_rx = ops.iter().position(|&o| o == SET_RX).unwrap();
    assert_eq!(fk.log.last().unwrap()[..3], [WRITE_REGISTER, 0x08, 0xAC]);
    assert!(set_rx < ops.len() - 1);
    assert_eq!(d.mode(), Mode::Rx);
}

#[test]
fn irq_take_status_and_clear() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED | IRQ_HEADER_VALID;
    // Non-destructive status.
    assert_eq!(
        block_on(d.irq_status()).unwrap(),
        Irq::PREAMBLE_DETECTED | Irq::HEADER_VALID
    );
    assert_ne!(f.borrow().irq, 0);
    // Targeted clear.
    block_on(d.clear_irq(Irq::PREAMBLE_DETECTED)).unwrap();
    assert_eq!(f.borrow().irq, IRQ_HEADER_VALID);
    block_on(d.clear_irq(Irq::empty())).unwrap();
    // wait_irq: DIO1 high (HEADER_VALID routed), read + clear.
    assert_eq!(block_on(d.wait_irq()).unwrap(), Irq::HEADER_VALID);
    assert_eq!(f.borrow().irq, 0);
    // take_irq with nothing pending sends no clear.
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.take_irq()).unwrap(), Irq::empty());
    assert!(f.borrow().find(CLEAR_IRQ_STATUS).is_none());
}

fn arm_frame(f: &Shared, irq: u16, len: u8) {
    let mut fk = f.borrow_mut();
    fk.irq = irq;
    fk.rx_len = len;
    fk.rx_offset = 0x10;
    fk.pkt = [0xB4, 0xF6, 0xB0]; // -90 dBm, SNR -2.5 dB
    for i in 0..usize::from(len) {
        fk.buffer[0x10 + i] = i as u8;
    }
}

#[test]
fn read_rx_good_frame() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    arm_frame(&f, IRQ_RX_DONE, 20);
    assert_eq!(block_on(d.wait_irq()).unwrap(), Irq::RX_DONE);
    let mut buf = [0u8; 255];
    let meta = block_on(d.read_rx(&mut buf)).unwrap();
    assert_eq!(
        meta,
        RxMeta {
            len: 20,
            snr_q4: -10,
            rssi_dbm: -90
        }
    );
    assert_eq!(f32::from(meta.snr_q4) / 4.0, -2.5);
    assert_eq!(&buf[..20], &(0..20).collect::<Vec<u8>>()[..]);
    // Consumed: a second read has no frame.
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::NoFrame));
    // Continuous RX stays in RX.
    assert_eq!(d.mode(), Mode::Rx);
}

fn rx_one(f: &Shared) -> (RxMeta, (u32, u32), usize) {
    let mut d = ready(f);
    block_on(d.start_rx_continuous()).unwrap();
    arm_frame(f, IRQ_RX_DONE, 20);
    block_on(d.take_irq()).unwrap();
    let mut buf = [0u8; 255];
    let meta = block_on(d.read_rx(&mut buf)).unwrap();
    let reads = f
        .borrow()
        .opcodes()
        .iter()
        .filter(|&&o| o == GET_PACKET_STATUS)
        .count();
    (meta, d.rx_diag(), reads)
}

#[test]
fn normal_read_is_not_retried() {
    let f = Fake::sx1262();
    let (meta, diag, reads) = rx_one(&f);
    assert_eq!(meta.rssi_dbm, -90);
    assert_eq!((diag, reads), ((0, 0), 1));
}

#[test]
fn bad_status_is_retried_once() {
    // Each bad class: timeout, processing error, exec failure, and a wrong chip mode.
    for bad in [0x26u8, 0x28, 0x2A, 0x00, 0xFF] {
        let f = Fake::sx1262();
        f.borrow_mut().status_q = std::vec![bad];
        let (meta, diag, reads) = rx_one(&f);
        assert_eq!(meta.rssi_dbm, -90, "{bad:#x}");
        // The buffer-status read took the bad byte; packet status was read once, clean.
        assert_eq!((diag, reads), ((1, 0), 1), "{bad:#x}");
    }
    // Bad on packet status itself.
    let f = Fake::sx1262();
    f.borrow_mut().status_q = std::vec![GOOD_STATUS, 0x28];
    let (meta, diag, reads) = rx_one(&f);
    assert_eq!(meta.rssi_dbm, -90);
    assert_eq!((diag, reads), ((1, 0), 2));
    // Persistently bad: one retry only, then the answer is used.
    let f = Fake::sx1262();
    f.borrow_mut().status_q = std::vec![GOOD_STATUS, 0x28, 0x28];
    let (_, diag, reads) = rx_one(&f);
    assert_eq!((diag, reads), ((1, 0), 2));
}

#[test]
fn zero_rssi_is_retried_then_counted() {
    // Zero first, good on retry: not counted as zero.
    let f = Fake::sx1262();
    f.borrow_mut().pkt_q = std::vec![[0, 0xF6, 0xB0]];
    let (meta, diag, reads) = rx_one(&f);
    assert_eq!((meta.rssi_dbm, diag, reads), (-90, (1, 0), 2));
    // Zero persists: delivered and counted.
    let f = Fake::sx1262();
    f.borrow_mut().pkt_q = std::vec![[0, 0xF6, 0xB0], [0, 0xF6, 0xB0]];
    let (meta, diag, reads) = rx_one(&f);
    assert_eq!(
        (meta.rssi_dbm, meta.snr_q4, diag, reads),
        (0, -10, (1, 1), 2)
    );
}

#[test]
fn read_rx_rejections() {
    let cases: [(u16, u8, u8, Error<Infallible>); 4] = [
        (
            IRQ_RX_DONE | IRQ_CRC_ERR,
            20,
            LORA_RX_HEADER_CRC_ON,
            Error::Crc,
        ),
        (
            IRQ_RX_DONE | IRQ_HEADER_ERR,
            20,
            LORA_RX_HEADER_CRC_ON,
            Error::Header,
        ),
        (IRQ_RX_DONE, 0, LORA_RX_HEADER_CRC_ON, Error::EmptyFrame),
        (IRQ_RX_DONE, 20, 0, Error::HeaderWithoutCrc),
    ];
    for (irq, len, crc_reg, want) in cases {
        let f = Fake::sx1262();
        let mut d = ready(&f);
        block_on(d.start_rx_continuous()).unwrap();
        arm_frame(&f, irq, len);
        f.borrow_mut().regs.insert(REG_LORA_RX_HEADER_CRC, crc_reg);
        block_on(d.take_irq()).unwrap();
        let mut buf = [0u8; 255];
        assert_eq!(block_on(d.read_rx(&mut buf)), Err(want));
        assert!(f.borrow().find(READ_BUFFER).is_none());
    }
    // Without any RX_DONE.
    let f = Fake::sx1262();
    let mut d = ready(&f);
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::NoFrame));
}

/// Arms a frame and reads it with `read_rx_any`; the frame bytes land in `buf`.
fn read_any(
    irq: u16,
    len: u8,
    crc_reg: u8,
) -> (Shared, Result<RxRead, Error<Infallible>>, [u8; 255]) {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    arm_frame(&f, irq, len);
    f.borrow_mut().regs.insert(REG_LORA_RX_HEADER_CRC, crc_reg);
    block_on(d.take_irq()).unwrap();
    let mut buf = [0u8; 255];
    let r = block_on(d.read_rx_any(&mut buf));
    (f, r, buf)
}

#[test]
fn read_rx_any_returns_a_crc_failed_frame_as_damaged() {
    let (f, r, buf) = read_any(
        IRQ_RX_DONE | IRQ_CRC_ERR | IRQ_HEADER_VALID,
        20,
        LORA_RX_HEADER_CRC_ON,
    );
    let meta = RxMeta {
        len: 20,
        snr_q4: -10,
        rssi_dbm: -90,
    };
    assert_eq!(r, Ok(RxRead::Damaged(meta)));
    assert_eq!(&buf[..20], &(0..20).collect::<Vec<u8>>()[..]);
    assert!(f.borrow().find(READ_BUFFER).is_some());
}

#[test]
fn read_rx_any_reads_a_clean_frame_as_clean() {
    let (_, r, buf) = read_any(IRQ_RX_DONE, 20, LORA_RX_HEADER_CRC_ON);
    assert_eq!(
        r.map(|r| matches!(r, RxRead::Clean(m) if m.len == 20)),
        Ok(true)
    );
    assert_eq!(&buf[..20], &(0..20).collect::<Vec<u8>>()[..]);
}

#[test]
fn read_rx_any_still_rejects_what_read_rx_rejects() {
    let on = LORA_RX_HEADER_CRC_ON;
    let cases: [(u16, u8, u8, Error<Infallible>); 6] = [
        // CRC error without a valid header.
        (IRQ_RX_DONE | IRQ_CRC_ERR, 20, on, Error::Crc),
        // CRC error with a header error.
        (
            IRQ_RX_DONE | IRQ_CRC_ERR | IRQ_HEADER_ERR,
            20,
            on,
            Error::Crc,
        ),
        // Zero length.
        (
            IRQ_RX_DONE | IRQ_CRC_ERR | IRQ_HEADER_VALID,
            0,
            on,
            Error::Crc,
        ),
        // The header announces no CRC.
        (
            IRQ_RX_DONE | IRQ_CRC_ERR | IRQ_HEADER_VALID,
            20,
            0,
            Error::Crc,
        ),
        (IRQ_RX_DONE | IRQ_HEADER_ERR, 20, on, Error::Header),
        (IRQ_RX_DONE, 20, 0, Error::HeaderWithoutCrc),
    ];
    for (irq, len, crc_reg, want) in cases {
        let (f, r, _) = read_any(irq, len, crc_reg);
        assert_eq!(r, Err(want), "irq {irq:#x} len {len}");
        assert!(f.borrow().find(READ_BUFFER).is_none());
    }
}

#[test]
fn header_error_with_valid_header_is_a_crc_path_not_zombie() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    arm_frame(&f, IRQ_RX_DONE | IRQ_HEADER_ERR | IRQ_HEADER_VALID, 5);
    block_on(d.take_irq()).unwrap();
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)).unwrap().len, 5);
}

#[test]
fn cad_free_busy_and_timeout() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    let p = cad_params_for(&modem());
    assert_eq!(
        p,
        CadParams {
            det_peak: 22,
            det_min: 10,
            symbols: 4
        }
    );
    f.borrow_mut().cad_result = Some(false);
    assert_eq!(block_on(d.cad(&p)), Ok(false));
    assert_eq!(
        f.borrow().find(SET_CAD_PARAMS).unwrap(),
        [SET_CAD_PARAMS, 0x02, 22, 10, CAD_ONLY, 0, 0, 0]
    );
    assert_eq!(d.mode(), Mode::Standby);
    f.borrow_mut().cad_result = Some(true);
    assert_eq!(block_on(d.cad(&p)), Ok(true));
    f.borrow_mut().cad_result = None;
    assert_eq!(block_on(d.cad(&p)), Err(Error::CadTimeout));
    assert_eq!(d.mode(), Mode::Standby);
    // DIO1 without CAD_DONE: one wait, then an error, no re-wait.
    f.borrow_mut().cad_stray_irq = IRQ_TX_DONE;
    assert_eq!(block_on(d.cad(&p)), Err(Error::CadNotDone(Irq::TX_DONE)));
    assert_eq!(d.mode(), Mode::Standby);
    assert_eq!(
        f.borrow()
            .opcodes()
            .iter()
            .rev()
            .take_while(|&&op| op != SET_CAD)
            .filter(|&&op| op == GET_IRQ_STATUS)
            .count(),
        1
    );
    f.borrow_mut().cad_stray_irq = 0;
    assert_eq!(
        block_on(d.cad(&CadParams { symbols: 3, ..p })),
        Err(Error::InvalidConfig(ConfigError::CadSymbols))
    );
}

#[test]
fn tx_sequence() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    let frame = [0x11u8, 0x00, 1, 2, 3];
    block_on(d.start_tx(&frame)).unwrap();
    {
        let fk = f.borrow();
        assert_eq!(&fk.buffer[..5], &frame);
        assert_eq!(
            fk.find(SET_PACKET_PARAMS).unwrap(),
            [SET_PACKET_PARAMS, 0, 32, 0x00, 5, 0x01, 0x00]
        );
        assert_eq!(fk.reg(REG_TX_CLAMP_CFG) & 0x1E, 0x1E);
        // 10 s floor = 640_000 steps = 0x09C400.
        assert_eq!(fk.find(SET_TX).unwrap(), [SET_TX, 0x09, 0xC4, 0x00]);
        // PA re-asserted between the buffer write and SetTx.
        let ops = fk.opcodes();
        let pa = ops.iter().rposition(|&o| o == SET_PA_CONFIG).unwrap();
        let wb = ops.iter().position(|&o| o == WRITE_BUFFER).unwrap();
        let tx = ops.iter().position(|&o| o == SET_TX).unwrap();
        assert!(wb < pa && pa < tx);
        assert_eq!(fk.rx_en_log.last(), Some(&false));
    }
    assert_eq!(d.mode(), Mode::Tx);
    f.borrow_mut().irq = IRQ_TX_DONE;
    assert_eq!(block_on(d.wait_irq()).unwrap(), Irq::TX_DONE);
    assert_eq!(d.mode(), Mode::Standby);
    // After TX the next RX start rewrites the packet length.
    f.borrow_mut().log.clear();
    block_on(d.start_rx_continuous()).unwrap();
    assert_eq!(
        f.borrow().find(SET_PACKET_PARAMS).unwrap(),
        [SET_PACKET_PARAMS, 0, 32, 0x00, 0xFF, 0x01, 0x00]
    );
}

/// The commands that decide how a CAD-then-TX leaves the chip, in order, with their arguments.
fn lbt_steps(f: &Shared) -> Vec<Vec<u8>> {
    const SHOWN: [u8; 6] = [
        SET_STANDBY,
        WRITE_BUFFER,
        SET_TX_PARAMS,
        SET_CAD_PARAMS,
        SET_CAD,
        SET_TX,
    ];
    let fk = f.borrow();
    fk.log
        .iter()
        .filter(|w| SHOWN.contains(&w[0]))
        .cloned()
        .collect()
}

/// Up to and including SetCad: the frame is staged with the chip's lowest power.
fn lbt_steps_to_cad() -> Vec<Vec<u8>> {
    std::vec![
        std::vec![SET_STANDBY, STANDBY_RC],
        std::vec![WRITE_BUFFER, 0x00, 1, 2, 3],
        std::vec![SET_TX_PARAMS, 0xF7, RAMP_40_US], // -9 dBm
        std::vec![SET_STANDBY, STANDBY_RC],
        std::vec![SET_CAD_PARAMS, 0x02, 22, 10, CAD_LBT, 0, 0, 0],
        std::vec![SET_CAD],
    ]
}

#[test]
fn cad_then_tx_clear_keeps_the_oscillator_until_the_full_power_tx() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().log.clear();
    f.borrow_mut().cad_result = Some(false);
    let p = cad_params_for(&modem());
    assert_eq!(block_on(d.cad_then_tx(&p, &[1, 2, 3])), Ok(CadTx::Started));
    let mut want = lbt_steps_to_cad();
    want.extend([
        std::vec![SET_STANDBY, STANDBY_XOSC],
        std::vec![SET_TX_PARAMS, 22, RAMP_800_US],
        std::vec![SET_TX, 0x09, 0xC4, 0x00],
    ]);
    assert_eq!(lbt_steps(&f), want);
    {
        let fk = f.borrow();
        assert_eq!(&fk.buffer[..3], &[1, 2, 3]);
        assert_eq!(
            fk.find(SET_PACKET_PARAMS).unwrap(),
            [SET_PACKET_PARAMS, 0, 32, 0x00, 3, 0x01, 0x00]
        );
        assert_eq!(fk.reg(REG_TX_CLAMP_CFG) & 0x1E, 0x1E);
        assert_eq!(
            fk.irq, 0,
            "nothing of the CAD or the low-power start is left"
        );
        assert_eq!(fk.status, STATUS_TX);
        assert_eq!(fk.rx_en_log.last(), Some(&false));
        // No slow work (buffer, registers, PA) between the verdict and SetTx.
        let ops = fk.opcodes();
        let cad = ops.iter().rposition(|&o| o == SET_CAD).unwrap();
        assert_eq!(
            ops[cad + 1..],
            [
                GET_IRQ_STATUS,
                CLEAR_IRQ_STATUS,
                SET_STANDBY,
                SET_TX_PARAMS,
                CLEAR_IRQ_STATUS,
                GET_PACKET_TYPE,
                SET_TX
            ]
        );
    }
    assert_eq!(d.mode(), Mode::Tx);
    f.borrow_mut().irq = IRQ_TX_DONE;
    assert_eq!(block_on(d.wait_irq()).unwrap(), Irq::TX_DONE);
    assert_eq!(d.mode(), Mode::Standby);
}

/// The host was late: the low-power start already ended. The frame is still sent in full, and
/// its TX_DONE is the only one the caller sees.
#[test]
fn cad_then_tx_ignores_the_end_of_the_low_power_start() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    f.borrow_mut().cad_result = Some(false);
    f.borrow_mut().cad_stray_irq = IRQ_TX_DONE;
    let p = cad_params_for(&modem());
    assert_eq!(block_on(d.cad_then_tx(&p, &[1, 2, 3])), Ok(CadTx::Started));
    assert_eq!(f.borrow().irq, 0);
    assert_eq!(f.borrow().log.last().unwrap()[0], SET_TX);
    assert_eq!(d.mode(), Mode::Tx);
}

#[test]
fn cad_then_tx_busy_ends_in_standby_rc_and_rx_follows() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    f.borrow_mut().cad_result = Some(true);
    let p = cad_params_for(&modem());
    assert_eq!(block_on(d.cad_then_tx(&p, &[1, 2, 3])), Ok(CadTx::Busy));
    let mut want = lbt_steps_to_cad();
    want.push(std::vec![SET_STANDBY, STANDBY_RC]);
    assert_eq!(lbt_steps(&f), want);
    assert_eq!(d.mode(), Mode::Standby);
    assert_eq!(f.borrow().rx_en_log.last(), Some(&false));

    // Back to either kind of RX, with the receive packet length again.
    f.borrow_mut().log.clear();
    block_on(d.start_rx_continuous()).unwrap();
    assert_eq!(
        f.borrow().find(SET_PACKET_PARAMS).unwrap(),
        [SET_PACKET_PARAMS, 0, 32, 0x00, 0xFF, 0x01, 0x00]
    );
    assert_eq!(f.borrow().rx_en_log.last(), Some(&true));
    assert_eq!(block_on(d.cad_then_tx(&p, &[1, 2, 3])), Ok(CadTx::Busy));
    assert_eq!(block_on(d.start_rx_duty_cycle(&WIN)), Ok(true));
    assert!(f.borrow().dc_running);

    // The low power of the refused send does not leak into a send without a CAD.
    f.borrow_mut().log.clear();
    block_on(d.start_tx(&[1, 2, 3])).unwrap();
    assert_eq!(
        f.borrow().find(SET_TX_PARAMS).unwrap(),
        [SET_TX_PARAMS, 22, RAMP_800_US]
    );
}

#[test]
fn cad_then_tx_errors_send_nothing_and_standby_ends_them() {
    let p = cad_params_for(&modem());
    // No CAD_DONE, and a DIO1 edge without it.
    for (stray, want) in [
        (0, Error::CadTimeout),
        (IRQ_TX_DONE, Error::CadNotDone(Irq::TX_DONE)),
    ] {
        let f = Fake::sx1262();
        let mut d = ready(&f);
        f.borrow_mut().cad_stray_irq = stray;
        assert_eq!(block_on(d.cad_then_tx(&p, &[1, 2, 3])), Err(want));
        assert!(f.borrow().find(SET_TX).is_none());
        assert_eq!(f.borrow().status, 0x22);
        assert_eq!(d.mode(), Mode::Standby);
        assert_eq!(f.borrow().rx_en_log.last(), Some(&false));
    }
    // BUSY stays high once: before the verdict is read (the chip already transmits), with the
    // oscillator held, and just before SetTx.
    for ops in [
        &[SET_CAD][..],
        &[SET_CAD, SET_STANDBY],
        &[SET_CAD, SET_STANDBY, CLEAR_IRQ_STATUS],
    ] {
        let f = Fake::sx1262();
        let mut d = ready(&f);
        f.borrow_mut().cad_result = Some(false);
        f.borrow_mut().stall_after = ops.to_vec();
        assert_eq!(
            block_on(d.cad_then_tx(&p, &[1, 2, 3])),
            Err(Error::BusyTimeout),
            "{ops:02x?}"
        );
        assert!(f.borrow().stall_after.is_empty(), "{ops:02x?}");
        assert!(f.borrow().find(SET_TX).is_none(), "{ops:02x?}");
        // The caller's part: PA and oscillator off, then RX as after any refusal.
        block_on(d.standby()).unwrap();
        assert_eq!(f.borrow().status, 0x22, "{ops:02x?}");
        assert_eq!(d.mode(), Mode::Standby, "{ops:02x?}");
        assert_eq!(f.borrow().rx_en_log.last(), Some(&false), "{ops:02x?}");
        assert_eq!(
            block_on(d.start_rx_duty_cycle(&WIN)),
            Ok(true),
            "{ops:02x?}"
        );
    }
}

#[test]
fn cad_then_tx_rejections_never_reach_the_cad() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    let p = cad_params_for(&modem());
    assert_eq!(
        block_on(d.cad_then_tx(&p, &[])),
        Err(Error::InvalidLength(0))
    );
    assert_eq!(
        block_on(d.cad_then_tx(&p, &[0; 256])),
        Err(Error::InvalidLength(256))
    );
    assert!(f.borrow().log.is_empty());
    assert_eq!(
        block_on(d.cad_then_tx(&CadParams { symbols: 3, ..p }, &[1])),
        Err(Error::InvalidConfig(ConfigError::CadSymbols))
    );
    assert!(f.borrow().find(SET_CAD).is_none());
    assert_eq!(f.borrow().status, 0x22);
    let f = Fake::sx1262();
    let mut d = dut(&f);
    assert_eq!(block_on(d.cad_then_tx(&p, &[1])), Err(Error::NotProbed));
}

/// The SX1261's low-power PA goes lower: its own minimum is used.
#[test]
fn cad_then_tx_uses_the_lowest_power_of_the_part() {
    let f = Fake::sx1262();
    let mut d = dut_for(&f, LoraChipKind::Sx1261);
    block_on(d.probe()).unwrap();
    block_on(d.init(&LoraHwCaps {
        chip: LoraChipKind::Sx1261,
        max_power_dbm: 14,
        ..HW
    }))
    .unwrap();
    let cfg = ModemConfig {
        tx_power_dbm: 14,
        ..modem()
    };
    block_on(d.configure(&cfg)).unwrap();
    f.borrow_mut().log.clear();
    f.borrow_mut().cad_result = Some(false);
    block_on(d.cad_then_tx(&cad_params_for(&cfg), &[1])).unwrap();
    let powers: Vec<u8> = f
        .borrow()
        .log
        .iter()
        .filter(|w| w[0] == SET_TX_PARAMS)
        .map(|w| w[1])
        .collect();
    // -17 dBm for the start that holds the oscillator, then what a plain send uses.
    let plain = tables::pa_setting(LoraChipKind::Sx1261, 14).power;
    assert_eq!(powers, [0xEF, plain.to_be_bytes()[0]]);
}

/// Without a CAD the send is one SetTx from STDBY_RC at full power; the oscillator hold and the
/// low-power start belong to the CAD path only.
#[test]
fn start_tx_from_rx_has_no_oscillator_hold() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().log.clear();
    block_on(d.start_tx(&[1, 2, 3])).unwrap();
    assert_eq!(
        lbt_steps(&f),
        [
            std::vec![SET_STANDBY, STANDBY_RC],
            std::vec![WRITE_BUFFER, 0x00, 1, 2, 3],
            std::vec![SET_TX_PARAMS, 22, RAMP_800_US],
            std::vec![SET_TX, 0x09, 0xC4, 0x00],
        ]
    );
}

/// A board with every RF line the driver knows.
fn all_lines(f: &Shared) -> Sx126x<Spi, Busy, Dio1, Out, Out, Line, NoDelay> {
    let mut d = Sx126x::new(
        Spi(f.clone()),
        Sx126xPins {
            busy: Busy(f.clone()),
            dio1: Dio1(f.clone()),
            reset: Out(f.clone(), true),
            rx_en: Some(Out(f.clone(), false)),
            tx_en: Some(Line(f.clone(), "tx_en")),
            lna_bypass: Some(Line(f.clone(), "lna")),
        },
        NoDelay,
        LoraChipKind::Sx1262,
    );
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    block_on(d.configure(&modem())).unwrap();
    f.borrow_mut().events.clear();
    d
}

/// The events after the last SetCad.
fn after_cad(f: &Shared) -> Vec<Ev> {
    let fk = f.borrow();
    let cad = fk
        .events
        .iter()
        .rposition(|e| *e == Ev::Spi(std::vec![SET_CAD]));
    fk.events[cad.unwrap() + 1..].to_vec()
}

fn lines(rx: bool, tx: bool) -> [Ev; 3] {
    [
        Ev::Pin("rx_en", rx),
        Ev::Pin("tx_en", tx),
        Ev::Pin("lna", tx),
    ]
}

/// After a clear CAD the chip is transmitting: no RF line moves until it was told to stop.
#[test]
fn cad_then_tx_stops_the_low_power_start_before_any_rf_line_moves() {
    let f = Fake::sx1262();
    let mut d = all_lines(&f);
    let p = cad_params_for(&modem());
    f.borrow_mut().cad_result = Some(false);
    assert_eq!(block_on(d.cad_then_tx(&p, &[1, 2, 3])), Ok(CadTx::Started));
    let [rx, tx, lna] = lines(false, true);
    let ev = after_cad(&f);
    assert_eq!(
        ev[2..],
        [
            Ev::Spi(std::vec![SET_STANDBY, STANDBY_XOSC]),
            rx,
            tx,
            lna,
            Ev::Spi(std::vec![SET_TX_PARAMS, 22, RAMP_800_US]),
            Ev::Spi(std::vec![CLEAR_IRQ_STATUS, 0x03, 0xFF]),
            Ev::Spi(std::vec![GET_PACKET_TYPE]),
            Ev::Spi(std::vec![SET_TX, 0x09, 0xC4, 0x00]),
        ]
    );
    // Before that, only the verdict: read and cleared.
    assert!(matches!(&ev[0], Ev::Spi(w) if w[0] == GET_IRQ_STATUS));
    assert_eq!(ev[1], Ev::Spi(std::vec![CLEAR_IRQ_STATUS, 0x00, 0x80]));

    // Busy: standby, then the lines off.
    f.borrow_mut().cad_result = Some(true);
    assert_eq!(block_on(d.cad_then_tx(&p, &[1, 2, 3])), Ok(CadTx::Busy));
    let mut want = std::vec![Ev::Spi(std::vec![SET_STANDBY, STANDBY_RC])];
    want.extend(lines(false, false));
    assert_eq!(after_cad(&f)[2..], want);
}

/// Without a CAD the lines still move before the IRQ clear and SetTx.
#[test]
fn start_tx_sets_the_rf_lines_before_the_irq_clear() {
    let f = Fake::sx1262();
    let mut d = all_lines(&f);
    block_on(d.start_tx(&[1, 2, 3])).unwrap();
    let mut want = lines(false, true).to_vec();
    want.extend([
        Ev::Spi(std::vec![CLEAR_IRQ_STATUS, 0x03, 0xFF]),
        Ev::Spi(std::vec![GET_PACKET_TYPE]),
        Ev::Spi(std::vec![SET_TX, 0x09, 0xC4, 0x00]),
    ]);
    let fk = f.borrow();
    assert_eq!(fk.events[fk.events.len() - 6..], want);
}

/// BUSY times out after a clear verdict and again in the caller's standby: the chip may still be
/// transmitting, so the next RX entry must stop it itself, also after a full-length frame.
#[test]
fn rx_entry_stops_a_chip_that_two_busy_timeouts_left_transmitting() {
    let p = cad_params_for(&modem());
    for stall in [&[SET_CAD][..], &[SET_CAD, CLEAR_IRQ_STATUS]] {
        for len in [3, 255] {
            for duty_cycle in [false, true] {
                let f = Fake::sx1262();
                let mut d = ready(&f);
                f.borrow_mut().cad_result = Some(false);
                f.borrow_mut().stall_after = stall.to_vec();
                let data = [0x55; 255];
                let r = block_on(d.cad_then_tx(&p, &data[..len]));
                assert_eq!(r, Err(Error::BusyTimeout));
                f.borrow_mut().stall_next = true;
                assert_eq!(block_on(d.standby()), Err(Error::BusyTimeout));
                assert_eq!(f.borrow().status, STATUS_TX);
                assert_eq!(d.mode(), Mode::Tx);

                f.borrow_mut().log.clear();
                if duty_cycle {
                    assert_eq!(block_on(d.start_rx_duty_cycle(&WIN)), Ok(true));
                } else {
                    block_on(d.start_rx_continuous()).unwrap();
                }
                assert_eq!(f.borrow().log[0], [SET_STANDBY, STANDBY_RC], "{len}");
                assert_eq!(d.mode(), Mode::Rx);
            }
        }
    }
}

#[test]
fn tx_rejects_bad_lengths() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    assert_eq!(block_on(d.start_tx(&[])), Err(Error::InvalidLength(0)));
    assert_eq!(
        block_on(d.start_tx(&[0; 256])),
        Err(Error::InvalidLength(256))
    );
    assert!(f.borrow().log.is_empty());
    block_on(d.start_tx(&[0; 255])).unwrap();
}

#[test]
fn standby_rssi_and_status() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().rssi_raw = 0xF0;
    assert_eq!(block_on(d.rssi_inst()), Ok(-120));
    assert_eq!(block_on(d.status()), Ok(0x52));
    block_on(d.standby()).unwrap();
    assert_eq!(d.mode(), Mode::Standby);
    assert_eq!(f.borrow().rx_en_log.last(), Some(&false));
    f.borrow_mut().device_errors = 0x0040;
    assert_eq!(block_on(d.device_errors()), Ok(0x0040));
}

#[test]
fn agc_reset_sequence() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.agc_reset()).unwrap();
    let fk = f.borrow();
    let ops = fk.opcodes();
    let pos = |op| ops.iter().position(|&o| o == op).unwrap();
    assert_eq!(fk.find(SET_SLEEP).unwrap(), [SET_SLEEP, SLEEP_WARM_START]);
    assert!(pos(SET_SLEEP) < pos(CALIBRATE));
    assert!(pos(CALIBRATE) < pos(CALIBRATE_IMAGE));
    assert!(fk.find(SET_DIO2_AS_RF_SWITCH_CTRL).is_some());
    assert_eq!(fk.log.last().unwrap()[..3], [WRITE_REGISTER, 0x08, 0xAC]);
    assert_eq!(d.mode(), Mode::Standby);
}

#[test]
fn rx_gain_toggle() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    assert!(d.rx_boosted_gain());
    block_on(d.set_rx_boosted_gain(false)).unwrap();
    assert_eq!(f.borrow().reg(REG_RX_GAIN), 0x94);
    // Before init nothing is written.
    let f2 = Fake::sx1262();
    let mut d2 = dut(&f2);
    block_on(d2.set_rx_boosted_gain(false)).unwrap();
    assert!(f2.borrow().log.is_empty());
}

#[test]
fn trait_boost_matches_inherent() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(LoRaChip::set_rx_boosted(&mut d, false)).unwrap();
    assert!(!d.rx_boosted_gain());
    assert_eq!(f.borrow().reg(REG_RX_GAIN), 0x94);
    block_on(LoRaChip::set_rx_boosted(&mut d, true)).unwrap();
    assert_eq!(f.borrow().reg(REG_RX_GAIN), 0x96);
}

#[test]
fn sleep_is_cold_and_forgets_init() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    f.borrow_mut().log.clear();
    block_on(LoRaChip::sleep(&mut d)).unwrap();
    assert_eq!(f.borrow().find(SET_SLEEP).unwrap(), [SET_SLEEP, 0x00]);
    assert_eq!(d.mode(), Mode::Unknown);
    assert_eq!(f.borrow().log.len(), 1);
    // NRESET is held low and the chip must be probed again.
    assert_eq!(f.borrow().reset_log.last(), Some(&false));
    assert!(d.info().is_none());
    assert!(matches!(
        block_on(d.start_rx_continuous()),
        Err(Error::NotProbed)
    ));
    let n = f.borrow().reset_log.len();
    block_on(d.probe()).unwrap();
    assert_eq!(
        f.borrow().reset_log[n..],
        [false, true],
        "probe pulses NRESET"
    );
    // The chip must be initialised again.
    assert!(matches!(
        block_on(d.start_rx_continuous()),
        Err(Error::NotInitialized)
    ));
    // Not probed: held in reset too, without touching the bus.
    let f2 = Fake::sx1262();
    let mut d2 = dut(&f2);
    assert!(matches!(
        block_on(LoRaChip::sleep(&mut d2)),
        Err(Error::NotProbed)
    ));
    assert!(f2.borrow().log.is_empty());
    assert_eq!(f2.borrow().reset_log, [false]);
}

/// A chip that hangs, or that a restart did not find, draws no power while the node is off.
#[test]
fn sleep_holds_a_dead_chip_in_reset() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    f.borrow_mut().busy_stuck = true;
    assert_eq!(block_on(d.sleep()), Err(Error::BusyTimeout));
    assert_eq!(f.borrow().reset_log.last(), Some(&false));
    assert_eq!(f.borrow().rx_en_log.last(), Some(&false));

    let f = Fake::sx1262();
    let mut d = ready(&f);
    f.borrow_mut().silent = Some(0xFF);
    assert!(block_on(d.probe()).is_err());
    assert_eq!(f.borrow().reset_log.last(), Some(&true));
    assert_eq!(block_on(d.sleep()), Err(Error::NotProbed));
    assert_eq!(f.borrow().reset_log.last(), Some(&false));
}

#[test]
fn release_returns_parts() {
    let f = Fake::sx1262();
    let d = dut(&f);
    let (_spi, pins, _delay) = d.release();
    assert!(pins.rx_en.is_some());
    assert!(pins.tx_en.is_none());
}

// --- RX duty cycle, wake, heal, probe ---------------------------------------------------------

const WIN: DcWindow = DcWindow {
    rx_us: 10_000,
    sleep_us: 90_000,
};
/// 10 ms and 90 ms in 15.625 us steps.
const WIN_ARGS: [u8; 6] = [0x00, 0x02, 0x80, 0x00, 0x16, 0x80];

/// A driver cycling in duty-cycle RX, log cleared.
fn cycling(f: &Shared) -> Dut {
    let mut d = ready(f);
    assert_eq!(block_on(d.start_rx_duty_cycle(&WIN)), Ok(true));
    f.borrow_mut().log.clear();
    d
}

fn sleeping(f: &Shared) -> Dut {
    let d = cycling(f);
    f.borrow_mut().busy_high = true;
    d
}

#[test]
fn dc_steps_conversion() {
    assert_eq!(dc_steps(10_000), 640);
    assert_eq!(dc_steps(0), 64);
    assert_eq!(dc_steps(999), 64);
    assert_eq!(dc_steps(u32::MAX), 0xFF_FFFF);
}

#[test]
fn dc_start_sequence() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED;
    assert_eq!(block_on(d.start_rx_duty_cycle(&WIN)), Ok(true));
    let fk = f.borrow();
    assert_eq!(fk.irq, 0, "stale IRQs cleared");
    assert_eq!(fk.rx_en_log.last(), Some(&true));
    let ops = fk.opcodes();
    let gain = ops.iter().position(|&o| o == WRITE_REGISTER).unwrap();
    let stop = ops
        .iter()
        .position(|&o| o == SET_STOP_RX_TIMER_ON_PREAMBLE)
        .unwrap();
    assert!(gain < stop && stop + 1 == ops.len() - 1, "{ops:x?}");
    assert_eq!(fk.log[gain][..3], [WRITE_REGISTER, 0x08, 0xAC]);
    assert_eq!(fk.log[stop], [SET_STOP_RX_TIMER_ON_PREAMBLE, 0x01]);
    let mut want = std::vec![SET_RX_DUTY_CYCLE];
    want.extend_from_slice(&WIN_ARGS);
    assert_eq!(fk.log.last().unwrap(), &want);
    assert!(!ops.contains(&SET_RX), "no continuous SetRx");
    assert_eq!(d.mode(), Mode::Rx);
    // The retention list installed by init keeps the RX gain across the cycle's sleeps.
    assert_eq!(fk.reg(REG_RETENTION_LIST), 4);
    assert_eq!(
        [
            fk.reg(REG_RETENTION_LIST + 1),
            fk.reg(REG_RETENTION_LIST + 2)
        ],
        REG_RX_GAIN.to_be_bytes()
    );
}

#[test]
fn dc_start_needs_configuration() {
    let f = Fake::sx1262();
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    assert_eq!(
        block_on(d.start_rx_duty_cycle(&WIN)),
        Err(Error::NotInitialized)
    );
    block_on(d.init(&HW)).unwrap();
    assert_eq!(
        block_on(d.start_rx_duty_cycle(&WIN)),
        Err(Error::NotConfigured)
    );
}

#[test]
fn dc_start_from_a_sleeping_cycle_wakes_first() {
    let f = Fake::sx1262();
    let mut d = sleeping(&f);
    assert_eq!(block_on(d.start_rx_duty_cycle(&WIN)), Ok(true));
    assert_eq!(f.borrow().log[0], [SET_STANDBY, STANDBY_RC]);
}

/// Every entry point that talks to the chip wakes a sleeping one first with a bare NSS edge.
#[test]
fn every_entry_point_wakes_first() {
    macro_rules! check {
        ($name:expr, $first:expr, |$d:ident| $call:expr) => {{
            let f = Fake::sx1262();
            let mut $d = sleeping(&f);
            let _ = block_on(async { $call });
            let fk = f.borrow();
            assert_eq!(fk.log[0], $first, "{}", $name);
            assert!(!fk.busy_high, "{}", $name);
            if $first[0] == SET_STANDBY {
                assert_eq!(fk.stalls, 0, "{}", $name);
            }
        }};
    }
    const STBY: [u8; 2] = [SET_STANDBY, STANDBY_RC];
    const WAKE: [u8; 2] = [GET_STATUS, 0x00];
    let p = cad_params_for(&modem());
    let mut buf = [0u8; 255];
    check!("standby", STBY, |d| d.standby().await);
    check!("start_rx_continuous", STBY, |d| d
        .start_rx_continuous()
        .await);
    check!("start_tx", STBY, |d| d.start_tx(&[1, 2, 3]).await);
    check!("cad", STBY, |d| d.cad(&p).await);
    check!("cad_then_tx", STBY, |d| d.cad_then_tx(&p, &[1]).await);
    check!("cad_probe", STBY, |d| d.cad_probe(&p, 100).await);
    check!("agc_reset", STBY, |d| d.agc_reset().await);
    check!("recalibrate", STBY, |d| d.recalibrate().await);
    check!("sleep", STBY, |d| d.sleep().await);
    check!("rssi_inst", WAKE, |d| d.rssi_inst().await);
    check!("clear_irq", WAKE, |d| d.clear_irq(Irq::all()).await);
    check!("read_rx", WAKE, |d| d.read_rx(&mut buf).await);
    check!("status", WAKE, |d| d.status().await);
    check!("device_errors", WAKE, |d| d.device_errors().await);
    check!("read_registers", WAKE, |d| d
        .read_registers(REG_VERSION_STRING, &mut [0; 4])
        .await);
    check!("set_rx_boosted", WAKE, |d| LoRaChip::set_rx_boosted(
        &mut d, false
    )
    .await);
    check!("configure", STBY, |d| d.configure(&modem()).await);
    check!("init", STBY, |d| d.init(&HW).await);
}

#[test]
fn read_wake_resumes_the_cycle_right_after_the_read() {
    let f = Fake::sx1262();
    let mut d = sleeping(&f);
    block_on(d.rssi_inst()).unwrap();
    let fk = f.borrow();
    assert_eq!(fk.opcodes()[0], GET_STATUS);
    assert_eq!(
        fk.opcodes()[fk.log.len() - 3..],
        [
            CLEAR_IRQ_STATUS,
            SET_STOP_RX_TIMER_ON_PREAMBLE,
            SET_RX_DUTY_CYCLE
        ]
    );
    assert!(fk.dc_running);
    drop(fk);
    assert_eq!(d.mode(), Mode::Rx);
    assert_eq!(d.dc_heals(), 0);
    // An awake read does not restart anything.
    f.borrow_mut().log.clear();
    block_on(d.status()).unwrap();
    assert_eq!(f.borrow().opcodes(), [GET_STATUS]);
}

/// BUSY high for longer than a command takes is no proof of sleep: a chip that turns out to be in RX
/// may be receiving.
#[test]
fn a_read_never_restarts_the_cycle_of_a_chip_in_rx() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED | IRQ_HEADER_VALID;
    for _ in 0..2 {
        f.borrow_mut().stall_next = true;
        assert_eq!(block_on(d.check()), Ok(ChipHealth::Good));
    }
    let fk = f.borrow();
    assert!(!fk.stall_next && fk.opcodes().contains(&GET_STATUS));
    assert!(!fk.opcodes().contains(&SET_RX_DUTY_CYCLE));
    assert_eq!(fk.irq, IRQ_PREAMBLE_DETECTED | IRQ_HEADER_VALID);
}

#[test]
fn take_irq_while_sleeping_is_empty_without_spi() {
    let f = Fake::sx1262();
    let mut d = sleeping(&f);
    assert_eq!(block_on(d.take_irq()), Ok(Irq::empty()));
    assert!(f.borrow().log.is_empty());
    assert!(f.borrow().busy_high);
}

#[test]
fn leaving_an_awake_cycle_stops_it_without_a_stall() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    block_on(d.standby()).unwrap();
    let fk = f.borrow();
    assert_eq!(fk.log[0], [SET_STANDBY, STANDBY_RC]);
    assert_eq!(
        fk.log[1],
        [SET_STANDBY, STANDBY_RC],
        "repeated after the BUSY wait"
    );
    assert_eq!(fk.stalls, 0);
}

#[test]
fn header_error_without_header_clears_only_the_flag() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    f.borrow_mut().irq = IRQ_HEADER_ERR | IRQ_PREAMBLE_DETECTED;
    // Reported as read; only HEADER_ERR is cleared, the cycle is not restarted (a real packet
    // may have begun since the noise).
    assert_eq!(
        block_on(d.irq_status()),
        Ok(Irq::HEADER_ERR | Irq::PREAMBLE_DETECTED)
    );
    let fk = f.borrow();
    assert_eq!(fk.irq, IRQ_PREAMBLE_DETECTED);
    assert_eq!(fk.opcodes(), [GET_IRQ_STATUS, CLEAR_IRQ_STATUS]);
    assert_eq!(
        fk.find(CLEAR_IRQ_STATUS).unwrap(),
        [CLEAR_IRQ_STATUS, 0x00, 0x20]
    );
    drop(fk);
    assert_eq!(d.dc_heals(), 0);
    // With a valid header it is a real packet: left alone.
    f.borrow_mut().log.clear();
    f.borrow_mut().irq = IRQ_HEADER_ERR | IRQ_HEADER_VALID;
    assert_eq!(
        block_on(d.irq_status()),
        Ok(Irq::HEADER_ERR | Irq::HEADER_VALID)
    );
    assert_eq!(f.borrow().opcodes(), [GET_IRQ_STATUS]);
}

#[test]
fn garbage_status_is_reread_not_trusted() {
    for g in [0xFFu8, 0x00] {
        // Chip really healthy: second read decides, nothing terminal, no heal.
        let f = Fake::sx1262();
        let mut d = cycling(&f);
        f.borrow_mut().garbage_status = Some(g);
        assert_eq!(block_on(d.irq_status()), Ok(Irq::empty()), "{g:#x}");
        assert_eq!(d.dc_heals(), 0, "{g:#x}");
        assert_eq!(f.borrow().opcodes(), [GET_IRQ_STATUS, GET_IRQ_STATUS]);
        // Still tracked: a later parked check works.
        f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED;
        assert_eq!(block_on(d.dc_parked()), Ok(true), "{g:#x}");

        // Chip really in STBY_RC after waking: the re-read heals.
        let f = Fake::sx1262();
        let mut d = cycling(&f);
        {
            let mut fk = f.borrow_mut();
            fk.garbage_status = Some(g);
            fk.status = 0x22;
        }
        assert_eq!(block_on(d.irq_status()), Ok(Irq::empty()), "{g:#x}");
        assert_eq!(d.dc_heals(), 1, "{g:#x}");
        assert!(f.borrow().opcodes().contains(&SET_RX_DUTY_CYCLE));
    }
}

#[test]
fn cad_probe_from_a_cycle_disarms_stop_timer_and_clamps_timeout() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    f.borrow_mut().cad_result = Some(true);
    let p = cad_params_for(&modem());
    assert_eq!(block_on(d.cad_probe(&p, 0)), Ok(CadProbe::Busy));
    let fk = f.borrow();
    assert_eq!(fk.stalls, 0);
    assert_eq!(fk.find(SET_RX).unwrap(), [SET_RX, 0x00, 0x00, 0x01]);
    let ops = fk.opcodes();
    let stop = ops
        .iter()
        .rposition(|&o| o == SET_STOP_RX_TIMER_ON_PREAMBLE)
        .unwrap();
    assert_eq!(fk.log[stop], [SET_STOP_RX_TIMER_ON_PREAMBLE, 0x00]);
    assert_eq!(stop + 1, ops.iter().position(|&o| o == SET_RX).unwrap());
    drop(fk);
    // A later cycle entry re-arms the stop timer.
    block_on(d.start_rx_duty_cycle(&WIN)).unwrap();
    assert_eq!(
        f.borrow().find(SET_STOP_RX_TIMER_ON_PREAMBLE).unwrap(),
        [SET_STOP_RX_TIMER_ON_PREAMBLE, 0x01]
    );
}

#[test]
fn awake_window_leaves_cycle_only_when_the_call_reconfigures() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    block_on(d.rssi_inst()).unwrap();
    assert_eq!(d.mode(), Mode::Rx);
    assert!(!f.borrow().opcodes().contains(&GET_STATUS), "no wake edge");
    block_on(d.standby()).unwrap();
    assert_eq!(d.mode(), Mode::Standby);
    assert_eq!(
        block_on(d.dc_parked()),
        Ok(false),
        "cycle no longer tracked"
    );
}

#[test]
fn irq_status_while_sleeping_is_empty_without_spi() {
    let f = Fake::sx1262();
    let mut d = sleeping(&f);
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED;
    assert_eq!(block_on(d.irq_status()), Ok(Irq::empty()));
    assert!(f.borrow().log.is_empty());
    assert!(f.borrow().busy_high, "chip not disturbed");
    assert_eq!(d.dc_heals(), 0);
}

#[test]
fn irq_status_while_awake_reads_irqs() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED;
    assert_eq!(block_on(d.irq_status()), Ok(Irq::PREAMBLE_DETECTED));
    assert_eq!(f.borrow().opcodes(), [GET_IRQ_STATUS]);
    assert_eq!(d.dc_heals(), 0);
}

#[test]
fn stby_rc_status_heals_by_reissuing_the_cycle() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    {
        let mut fk = f.borrow_mut();
        fk.status = 0x22;
        fk.irq = IRQ_PREAMBLE_DETECTED;
    }
    assert_eq!(block_on(d.irq_status()), Ok(Irq::empty()));
    assert_eq!(d.dc_heals(), 1);
    let fk = f.borrow();
    let mut want = std::vec![SET_RX_DUTY_CYCLE];
    want.extend_from_slice(&WIN_ARGS);
    assert_eq!(fk.log.last().unwrap(), &want);
    assert_eq!(fk.status, 0x52);
    drop(fk);
    // Healthy now, IRQs were cleared by the restart: no further heal.
    assert_eq!(f.borrow().irq, 0);
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED;
    assert_eq!(block_on(d.irq_status()), Ok(Irq::PREAMBLE_DETECTED));
    assert_eq!(d.dc_heals(), 1);
}

#[test]
fn take_irq_heals_too() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    f.borrow_mut().status = 0x22;
    assert_eq!(block_on(d.take_irq()), Ok(Irq::empty()));
    assert_eq!(d.dc_heals(), 1);
    assert!(f.borrow().opcodes().contains(&SET_RX_DUTY_CYCLE));
}

#[test]
fn terminal_irq_ends_the_cycle_without_a_heal() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    {
        let mut fk = f.borrow_mut();
        fk.status = 0x22; // the chip returned to standby after the packet
        fk.irq = IRQ_RX_DONE;
        fk.rx_len = 5;
    }
    assert_eq!(block_on(d.take_irq()), Ok(Irq::RX_DONE));
    assert_eq!(d.dc_heals(), 0);
    assert!(!f.borrow().opcodes().contains(&SET_RX_DUTY_CYCLE));
    assert_eq!(d.mode(), Mode::Standby);
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)).unwrap().len, 5);
}

/// BUSY read low, then the chip fell asleep before the SPI transaction: the NSS edge wakes it
/// out of the cycle (STBY_RC, BUSY high). The driver waits for BUSY and restarts the cycle.
#[test]
fn busy_race_is_healed() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    f.borrow_mut().sleep_race = true;
    assert_eq!(block_on(d.irq_status()), Ok(Irq::empty()));
    assert_eq!(d.dc_heals(), 1);
    let fk = f.borrow();
    assert_eq!(
        fk.opcodes(),
        [
            GET_IRQ_STATUS,
            CLEAR_IRQ_STATUS,
            SET_STOP_RX_TIMER_ON_PREAMBLE,
            SET_RX_DUTY_CYCLE
        ]
    );
    assert!(!fk.busy_high, "heal waited for the wake");
    assert_eq!(fk.status, 0x52);
}

#[test]
fn busy_race_in_parked_check_is_healed() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    f.borrow_mut().sleep_race = true;
    assert_eq!(block_on(d.dc_parked()), Ok(false));
    assert_eq!(d.dc_heals(), 1);
}

#[test]
fn dc_parked_conditions() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    // Awake, in RX, preamble seen, no header: parked.
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED;
    assert_eq!(block_on(d.dc_parked()), Ok(true));
    // Header valid: a real packet.
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED | IRQ_HEADER_VALID;
    assert_eq!(block_on(d.dc_parked()), Ok(false));
    // No preamble.
    f.borrow_mut().irq = 0;
    assert_eq!(block_on(d.dc_parked()), Ok(false));
    assert_eq!(d.dc_heals(), 0);
    // Sleeping: never touched.
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED;
    f.borrow_mut().busy_high = true;
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.dc_parked()), Ok(false));
    assert!(f.borrow().log.is_empty());
    assert!(f.borrow().busy_high);
    // Not cycling at all.
    let f2 = Fake::sx1262();
    let mut d2 = ready(&f2);
    f2.borrow_mut().irq = IRQ_PREAMBLE_DETECTED;
    f2.borrow_mut().log.clear();
    assert_eq!(block_on(d2.dc_parked()), Ok(false));
    assert!(f2.borrow().log.is_empty());
}

#[test]
fn cad_probe_free_leaves_standby() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    let p = cad_params_for(&modem());
    f.borrow_mut().cad_result = Some(false);
    assert_eq!(block_on(d.cad_probe(&p, 2000)), Ok(CadProbe::Free));
    let fk = f.borrow();
    assert_eq!(
        fk.find(SET_CAD_PARAMS).unwrap(),
        [SET_CAD_PARAMS, 0x02, 22, 10, CAD_ONLY, 0, 0, 0]
    );
    assert!(!fk.opcodes().contains(&SET_RX));
    assert_eq!(fk.rx_en_log.last(), Some(&false));
    assert_eq!(d.mode(), Mode::Standby);
}

#[test]
fn cad_probe_busy_enters_timed_rx() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    let p = cad_params_for(&modem());
    f.borrow_mut().cad_result = Some(true);
    assert_eq!(block_on(d.cad_probe(&p, 2000)), Ok(CadProbe::Busy));
    let fk = f.borrow();
    // 2000 ms = 128000 steps = 0x01F400, single RX (not continuous).
    assert_eq!(fk.find(SET_RX).unwrap(), [SET_RX, 0x01, 0xF4, 0x00]);
    let ops = fk.opcodes();
    assert!(ops.iter().position(|&o| o == SET_CAD) < ops.iter().position(|&o| o == SET_RX));
    assert_eq!(fk.rx_en_log.last(), Some(&true));
    assert_eq!(fk.irq, 0);
    assert_eq!(d.mode(), Mode::Rx);
}

#[test]
fn cad_probe_errors() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    let p = cad_params_for(&modem());
    f.borrow_mut().cad_result = None;
    assert_eq!(block_on(d.cad_probe(&p, 100)), Err(Error::CadTimeout));
    assert_eq!(d.mode(), Mode::Standby);
    assert_eq!(
        block_on(d.cad_probe(&CadParams { symbols: 3, ..p }, 100)),
        Err(Error::InvalidConfig(ConfigError::CadSymbols))
    );
    let mut d2 = dut(&Fake::sx1262());
    assert_eq!(block_on(d2.cad_probe(&p, 100)), Err(Error::NotProbed));
}

#[test]
fn cad_probe_after_tx_restores_rx_packet_params() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_tx(&[1, 2, 3])).unwrap();
    f.borrow_mut().log.clear();
    f.borrow_mut().cad_result = Some(false);
    let p = cad_params_for(&modem());
    block_on(d.cad_probe(&p, 100)).unwrap();
    assert_eq!(f.borrow().find(SET_PACKET_PARAMS).unwrap()[4], 0xFF);
}

#[test]
fn sleep_from_a_sleeping_cycle_wakes_then_holds_reset() {
    let f = Fake::sx1262();
    let mut d = sleeping(&f);
    block_on(d.sleep()).unwrap();
    let fk = f.borrow();
    assert_eq!(fk.log[0], [SET_STANDBY, STANDBY_RC]);
    assert_eq!(fk.find(SET_SLEEP).unwrap(), [SET_SLEEP, 0x00]);
    assert_eq!(fk.reset_log.last(), Some(&false));
}

/// A duty-cycled chip leaves RX after a packet into the configured fallback mode
/// (`SetRxTxFallbackMode(FS)` from `init`), not STBY_RC. 0xC4 is the status byte the T1
/// answered with RX_DONE pending at 913.8/62.5/SF8 (mode 4 = FS, command status 2 = data
/// available). The frame must be taken and read, not dropped as an unreadable status.
#[test]
fn dc_rx_done_in_fallback_fs_is_taken_and_read() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    arm_frame(
        &f,
        IRQ_PREAMBLE_DETECTED | IRQ_HEADER_VALID | IRQ_RX_DONE,
        20,
    );
    let status = f.borrow().status_after_rx_ends();
    assert_eq!(
        status >> 4,
        MODE_FS,
        "init must leave the fake in the FS fallback"
    );
    f.borrow_mut().status = status;
    let irq = block_on(d.take_irq()).unwrap();
    assert!(irq.contains(Irq::RX_DONE), "RX_DONE lost: {irq:?}");
    // The chip stopped cycling by itself: the driver must not keep treating it as cycling.
    assert_eq!(d.mode(), Mode::Standby);
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)).map(|m| m.len), Ok(20));
    assert_eq!(&buf[..20], &(0..20).collect::<Vec<u8>>()[..]);
}

/// The status byte seen on hardware (0xC4: mode FS, bit 7 set) is accepted as it is.
#[test]
fn dc_hardware_fs_status_byte_is_accepted_with_a_terminal_irq() {
    for irq_bits in [IRQ_RX_DONE, IRQ_CRC_ERR, IRQ_TIMEOUT] {
        let f = Fake::sx1262();
        let mut d = cycling(&f);
        arm_frame(&f, irq_bits, 20);
        f.borrow_mut().status = 0xC4;
        let irq = block_on(d.take_irq()).unwrap();
        assert!(!irq.is_empty(), "{irq_bits:#x} lost");
        assert_eq!(d.mode(), Mode::Standby);
    }
}

/// FS with nothing terminal pending is not a state a duty cycle leaves the chip in: it is not
/// trusted, and nothing is read from it.
#[test]
fn dc_fs_status_without_a_terminal_irq_is_not_trusted() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED;
    f.borrow_mut().status = 0xC4;
    assert!(block_on(d.take_irq()).unwrap().is_empty());
    assert_eq!(d.mode(), Mode::Rx);
}

/// Services `first` as its own `take_irq`, optionally re-enters RX, then arms a frame with
/// `second` and services that too. Returns the device and the shared fake for reads.
fn two_step(first: u16, rearm: bool, second: u16) -> (Dut, Shared) {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().irq = first;
    block_on(d.take_irq()).unwrap();
    if rearm {
        block_on(d.start_rx_continuous()).unwrap();
    }
    arm_frame(&f, second, 20);
    f.borrow_mut()
        .regs
        .insert(REG_LORA_RX_HEADER_CRC, LORA_RX_HEADER_CRC_ON);
    block_on(d.take_irq()).unwrap();
    (d, f)
}

#[test]
fn header_valid_in_an_earlier_take_irq_still_gives_a_damaged_read() {
    let (mut d, _) = two_step(IRQ_HEADER_VALID, false, IRQ_RX_DONE | IRQ_CRC_ERR);
    let mut buf = [0u8; 255];
    let r = block_on(d.read_rx_any(&mut buf));
    assert!(matches!(r, Ok(RxRead::Damaged(m)) if m.len == 20), "{r:?}");
    assert_eq!(&buf[..20], &(0..20).collect::<Vec<u8>>()[..]);
    // The latch is spent with the frame.
    assert_eq!(block_on(d.read_rx_any(&mut buf)), Err(Error::NoFrame));
}

#[test]
fn read_rx_keeps_rejecting_a_crc_failure_after_an_earlier_header() {
    let (mut d, _) = two_step(IRQ_HEADER_VALID, false, IRQ_RX_DONE | IRQ_CRC_ERR);
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::Crc));
}

#[test]
fn header_error_alone_never_becomes_damaged() {
    let (mut d, _) = two_step(IRQ_HEADER_ERR, false, IRQ_RX_DONE | IRQ_CRC_ERR);
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx_any(&mut buf)), Err(Error::Crc));
}

#[test]
fn header_memory_is_dropped_on_timeout_and_rx_reentry() {
    let mut buf = [0u8; 255];
    let (mut d, _) = two_step(
        IRQ_HEADER_VALID | IRQ_TIMEOUT,
        false,
        IRQ_RX_DONE | IRQ_CRC_ERR,
    );
    assert_eq!(block_on(d.read_rx_any(&mut buf)), Err(Error::Crc));
    let (mut d, _) = two_step(IRQ_HEADER_VALID, true, IRQ_RX_DONE | IRQ_CRC_ERR);
    assert_eq!(block_on(d.read_rx_any(&mut buf)), Err(Error::Crc));
}

/// Services a HEADER_VALID on its own, as the radio service does at the header interrupt.
fn latch_header(d: &mut Dut, f: &Shared) {
    f.borrow_mut().irq = IRQ_HEADER_VALID;
    block_on(d.take_irq()).unwrap();
}

/// A frame whose payload CRC failed and whose header interrupt was never seen: services it and
/// reads it with `read_rx_any`. FS status with a terminal IRQ is what a duty-cycled chip shows.
fn crc_only_read(d: &mut Dut, f: &Shared) -> Result<RxRead, Error<Infallible>> {
    arm_frame(f, IRQ_RX_DONE | IRQ_CRC_ERR, 20);
    f.borrow_mut().status = 0xC4;
    block_on(d.take_irq()).unwrap();
    let mut buf = [0u8; 255];
    block_on(d.read_rx_any(&mut buf))
}

/// Latches a header on a chip in continuous RX, runs `path`, then checks that a CRC-only frame
/// is not captured as damaged.
fn latch_then_path_drops_it(path: impl FnOnce(&mut Dut, &Shared)) {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    latch_header(&mut d, &f);
    path(&mut d, &f);
    assert_eq!(crc_only_read(&mut d, &f), Err(Error::Crc));
}

#[test]
fn header_memory_is_dropped_by_standby() {
    latch_then_path_drops_it(|d, _| block_on(d.standby()).unwrap());
}

#[test]
fn header_memory_is_dropped_by_sleep() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    latch_header(&mut d, &f);
    block_on(d.sleep()).unwrap();
    // Bring the chip back without any call that resets the IRQ state itself.
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    block_on(d.configure(&modem())).unwrap();
    assert_eq!(crc_only_read(&mut d, &f), Err(Error::Crc));
}

#[test]
fn header_memory_is_dropped_by_agc_reset() {
    latch_then_path_drops_it(|d, _| block_on(d.agc_reset()).unwrap());
}

#[test]
fn header_memory_is_dropped_by_start_rx_duty_cycle() {
    latch_then_path_drops_it(|d, _| assert_eq!(block_on(d.start_rx_duty_cycle(&WIN)), Ok(true)));
}

#[test]
fn header_memory_is_dropped_by_start_tx() {
    latch_then_path_drops_it(|d, _| block_on(d.start_tx(&[1, 2, 3])).unwrap());
}

#[test]
fn header_memory_is_dropped_by_cad_probe() {
    for det in [false, true] {
        latch_then_path_drops_it(|d, f| {
            f.borrow_mut().cad_result = Some(det);
            block_on(d.cad_probe(&cad_params_for(&modem()), 2000)).unwrap();
        });
    }
}

#[test]
fn header_memory_is_dropped_by_cad() {
    latch_then_path_drops_it(|d, f| {
        f.borrow_mut().cad_result = Some(false);
        block_on(d.cad(&cad_params_for(&modem()))).unwrap();
    });
}

#[test]
fn header_memory_is_dropped_by_the_duty_cycle_heal() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED | IRQ_HEADER_VALID;
    assert!(!block_on(d.take_irq()).unwrap().is_empty());
    // STBY_RC with nothing terminal: a command beat the chip into sleep; the cycle restarts.
    f.borrow_mut().irq = 0;
    f.borrow_mut().status = 0x22;
    assert!(block_on(d.take_irq()).unwrap().is_empty());
    assert_eq!(d.dc_heals(), 1);
    assert_eq!(crc_only_read(&mut d, &f), Err(Error::Crc));
}

#[test]
fn header_memory_is_dropped_by_dc_rearm_after_a_read_wake() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED | IRQ_HEADER_VALID;
    assert!(!block_on(d.take_irq()).unwrap().is_empty());
    // A sleeping chip read through `rssi_inst` is woken and its cycle restarted.
    f.borrow_mut().busy_high = true;
    block_on(d.rssi_inst()).unwrap();
    assert_eq!(crc_only_read(&mut d, &f), Err(Error::Crc));
}

#[test]
fn damaged_capture_works_with_the_header_taken_in_duty_cycle_mode() {
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    f.borrow_mut()
        .regs
        .insert(REG_LORA_RX_HEADER_CRC, LORA_RX_HEADER_CRC_ON);
    // Chip awake in RX with a valid header: read through dc_irq_read and dc_settle.
    f.borrow_mut().irq = IRQ_PREAMBLE_DETECTED | IRQ_HEADER_VALID;
    let irq = block_on(d.take_irq()).unwrap();
    assert!(irq.contains(Irq::HEADER_VALID));
    assert_eq!(f.borrow().irq & IRQ_HEADER_VALID, 0);
    let r = crc_only_read(&mut d, &f);
    assert!(matches!(r, Ok(RxRead::Damaged(m)) if m.len == 20), "{r:?}");
}

#[test]
fn a_plain_read_rx_spends_the_header_memory() {
    let (mut d, f) = two_step(IRQ_HEADER_VALID, false, IRQ_RX_DONE | IRQ_CRC_ERR);
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx(&mut buf)), Err(Error::Crc));
    // A second CRC-failed frame with no header interrupt of its own, no re-arm in between.
    assert_eq!(crc_only_read(&mut d, &f), Err(Error::Crc));
}

#[test]
fn damaged_read_of_an_empty_frame_after_a_latched_header_is_not_damaged() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    latch_header(&mut d, &f);
    arm_frame(&f, IRQ_RX_DONE | IRQ_CRC_ERR, 0);
    block_on(d.take_irq()).unwrap();
    let mut buf = [0u8; 255];
    assert_eq!(block_on(d.read_rx_any(&mut buf)), Err(Error::Crc));
}

#[test]
fn clean_frame_after_an_earlier_header_is_unchanged() {
    let (mut d, _) = two_step(IRQ_HEADER_VALID, false, IRQ_RX_DONE);
    let mut buf = [0u8; 255];
    let r = block_on(d.read_rx_any(&mut buf));
    assert!(matches!(r, Ok(RxRead::Clean(m)) if m.len == 20), "{r:?}");
    assert_eq!(&buf[..20], &(0..20).collect::<Vec<u8>>()[..]);
}

#[test]
fn fem_rx_gain_is_unsupported_without_the_line() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    assert!(!d.fem_rx_gain_supported());
    assert!(!LoRaChip::fem_rx_gain_supported(&d));
    // Refused, but the choice is kept (ZephCore records it too).
    assert!(!d.set_fem_rx_gain(false));
    assert!(!d.fem_rx_gain());
    assert!(!LoRaChip::set_fem_rx_gain(&mut d, true));
    assert!(d.fem_rx_gain());
    // RX and TX are unchanged by it.
    block_on(d.start_rx_continuous()).unwrap();
    assert_eq!(f.borrow().rx_en_log.last(), Some(&true));
}

#[test]
fn fem_line_is_low_in_rx_and_high_in_tx_with_the_lna_on() {
    let f = Fake::sx1262();
    let mut d = fem_ready(&f);
    assert!(d.fem_rx_gain_supported() && d.fem_rx_gain());
    block_on(d.start_rx_continuous()).unwrap();
    assert_eq!(lna(&f), Some(false));
    block_on(d.start_tx(&[1, 2, 3])).unwrap();
    assert_eq!(lna(&f), Some(true));
    block_on(d.standby()).unwrap();
    assert_eq!(lna(&f), Some(false));
    block_on(d.start_rx_continuous()).unwrap();
    assert_eq!(lna(&f), Some(false));
}

#[test]
fn fem_line_follows_a_cad_then_tx() {
    let f = Fake::sx1262();
    let mut d = fem_ready(&f);
    let p = cad_params_for(&modem());
    f.borrow_mut().cad_result = Some(true);
    assert_eq!(block_on(d.cad_then_tx(&p, &[1])), Ok(CadTx::Busy));
    assert!(!f.borrow().lna_log.contains(&true));
    f.borrow_mut().cad_result = Some(false);
    assert_eq!(block_on(d.cad_then_tx(&p, &[1])), Ok(CadTx::Started));
    assert_eq!(lna(&f), Some(true));
}

#[test]
fn fem_bypass_holds_the_line_high_outside_tx_too() {
    let f = Fake::sx1262();
    let mut d = fem_ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    // Applied at once while receiving.
    assert!(d.set_fem_rx_gain(false));
    assert_eq!(lna(&f), Some(true));
    assert!(!d.fem_rx_gain());
    // TX: high either way.
    block_on(d.start_tx(&[1])).unwrap();
    assert_eq!(lna(&f), Some(true));
    // Standby and RX keep the bypass (`tx || fem_rx_off`).
    block_on(d.standby()).unwrap();
    assert_eq!(lna(&f), Some(true));
    block_on(d.start_rx_continuous()).unwrap();
    assert_eq!(lna(&f), Some(true));
    // Back on: low at once in RX.
    assert!(d.set_fem_rx_gain(true));
    assert_eq!(lna(&f), Some(false));
}

#[test]
fn fem_change_outside_rx_waits_for_the_next_path_change() {
    let f = Fake::sx1262();
    let mut d = fem_ready(&f);
    block_on(d.start_tx(&[1])).unwrap();
    assert_eq!(lna(&f), Some(true));
    let n = f.borrow().lna_log.len();
    // In TX the line is not touched: the transmission keeps the LNA bypassed.
    assert!(d.set_fem_rx_gain(false));
    assert!(d.set_fem_rx_gain(true));
    assert_eq!(f.borrow().lna_log.len(), n);
    assert!(d.set_fem_rx_gain(false));
    block_on(d.start_rx_continuous()).unwrap();
    assert_eq!(lna(&f), Some(true));
    // Sleep parks it where the choice says, as ZephCore.
    block_on(d.sleep()).unwrap();
    assert_eq!(lna(&f), Some(true));
}

#[test]
fn release_returns_the_fem_line() {
    let f = Fake::sx1262();
    let d = fem_ready(&f);
    let (_, pins, _) = d.release();
    assert!(pins.lna_bypass.is_some() && pins.tx_en.is_none());
}

// --- chip health ------------------------------------------------------------

/// What a cold reset leaves behind.
fn cold_reset(f: &Shared) {
    let mut fk = f.borrow_mut();
    fk.status = 0x22;
    fk.dc_running = false;
    fk.regs.insert(REG_OCP, 0x18);
    fk.packet_type = PACKET_TYPE_GFSK;
}

/// OCP cannot tell: the transmit itself has set it by the time the chip would go on air.
#[test]
fn a_reset_chip_is_never_told_to_transmit() {
    let p = cad_params_for(&modem());
    for cad in [false, true] {
        let f = Fake::sx1262();
        let mut d = ready(&f);
        cold_reset(&f);
        f.borrow_mut().cad_result = Some(false);
        f.borrow_mut().log.clear();
        let e = if cad {
            block_on(d.cad_then_tx(&p, &[1])).unwrap_err()
        } else {
            block_on(d.start_tx(&[1])).unwrap_err()
        };
        assert_eq!(e, Error::SettingsLost(PACKET_TYPE_GFSK));
        assert_eq!(Dut::error_health(&e), ChipHealth::Reset);
        assert_eq!(f.borrow().reg(REG_OCP), OCP_SX1262);
        let ops = f.borrow().opcodes();
        assert!(!ops.contains(&SET_CAD) && !ops.contains(&SET_TX), "{cad}");
    }
}

/// No byte a bus sticks at lets a transmit begin.
#[test]
fn nothing_is_sent_over_a_bus_stuck_at_any_byte() {
    let p = cad_params_for(&modem());
    for byte in 0..=0xFF {
        for cad in [false, true] {
            let f = Fake::sx1262();
            let mut d = ready(&f);
            f.borrow_mut().cad_result = Some(false);
            f.borrow_mut().silent = Some(byte);
            f.borrow_mut().log.clear();
            let e = if cad {
                block_on(d.cad_then_tx(&p, &[1])).unwrap_err()
            } else {
                block_on(d.start_tx(&[1])).unwrap_err()
            };
            assert_eq!(e, Error::NoAnswer(byte));
            let ops = f.borrow().opcodes();
            assert!(!ops.contains(&SET_CAD) && !ops.contains(&SET_TX), "{byte}");
        }
    }
}

/// Its OCP is the same after a reset, so only the packet type can tell, before `configure` sets it.
#[test]
fn a_reset_sx1261_fails_the_next_configuration() {
    let f = Fake::sx1262();
    let mut d = dut_for(&f, LoraChipKind::Sx1261);
    let hw = LoraHwCaps {
        chip: LoraChipKind::Sx1261,
        max_power_dbm: 14,
        ..HW
    };
    let cfg = ModemConfig {
        tx_power_dbm: 14,
        ..modem()
    };
    block_on(async {
        d.probe().await.unwrap();
        d.init(&hw).await.unwrap();
        d.configure(&cfg).await.unwrap();
        cold_reset(&f);
        assert_eq!(f.borrow().reg(REG_OCP), OCP_SX1261);
        let e = d.configure(&cfg).await.unwrap_err();
        assert_eq!(e, Error::SettingsLost(PACKET_TYPE_GFSK));
        assert_eq!(d.config(), None);
    });
}

#[test]
fn reset_pulses_the_line_then_turns_the_rf_path_off_without_spi() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_tx(&[1])).unwrap();
    f.borrow_mut().log.clear();
    f.borrow_mut().reset_log.clear();
    block_on(d.reset()).unwrap();
    assert_eq!(f.borrow().reset_log, [false, true]);
    assert!(f.borrow().log.is_empty());
    assert_eq!(d.mode(), Mode::Unknown);
}

/// `init` sets OCP before anything else, so that a reset in the middle of it shows afterwards.
#[test]
fn a_reset_during_init_fails_the_configuration() {
    let f = Fake::sx1262();
    let mut d = dut(&f);
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    let ops = f.borrow().opcodes();
    let at = |op| ops.iter().position(|o| *o == op).unwrap();
    assert!(at(WRITE_REGISTER) < at(SET_REGULATOR_MODE));
    cold_reset(&f);
    // The rest of `init` set the type after the reset, so that only OCP can tell.
    f.borrow_mut().packet_type = PACKET_TYPE_LORA;
    assert_eq!(
        block_on(d.configure(&modem())),
        Err(Error::SettingsLost(0x18))
    );
}

#[test]
fn check_passes_a_sound_chip_in_every_mode_and_writes_nothing() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Good), "standby");
    block_on(d.start_rx_continuous()).unwrap();
    f.borrow_mut().log.clear();
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Good), "continuous RX");
    assert_eq!(
        f.borrow().log,
        [
            std::vec![READ_REGISTER, 0x08, 0xE7, 0x00],
            std::vec![GET_PACKET_TYPE]
        ]
    );
    // Awake in a duty cycle: read, and left alone.
    let f = Fake::sx1262();
    let mut d = cycling(&f);
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Good), "duty cycle");
    assert_eq!(f.borrow().opcodes(), [READ_REGISTER, GET_PACKET_TYPE]);
}

#[test]
fn check_sees_a_silent_bus_and_a_reset_chip() {
    for silent in [0x00, 0xFF] {
        let f = Fake::sx1262();
        let mut d = ready(&f);
        block_on(d.start_rx_continuous()).unwrap();
        f.borrow_mut().silent = Some(silent);
        assert_eq!(block_on(d.check()), Ok(ChipHealth::NoAnswer));
    }
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_rx_continuous()).unwrap();
    cold_reset(&f);
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Reset));
    // Put back into RX by the service, but without its settings.
    block_on(d.start_rx_continuous()).unwrap();
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Reset));
    // A transmit that failed halfway has written OCP again, and an SX1261 keeps it at the reset
    // value: the packet type shows it.
    f.borrow_mut().regs.insert(REG_OCP, OCP_SX1262);
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Reset));
    f.borrow_mut().packet_type = PACKET_TYPE_LORA;
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Good));
    f.borrow_mut().status = 0x22;
    assert_eq!(block_on(d.check()), Ok(ChipHealth::Reset));
}

#[test]
fn configure_fails_when_nothing_answers_and_writes_no_garbage() {
    for silent in [0x00, 0xFF] {
        let f = Fake::sx1262();
        let mut d = ready(&f);
        f.borrow_mut().regs.insert(REG_TX_MODULATION, 0xA5);
        f.borrow_mut().silent = Some(silent);
        assert_eq!(
            block_on(d.configure(&modem())),
            Err(Error::NoAnswer(silent))
        );
        assert_eq!(d.config(), None);
        assert_eq!(f.borrow().reg(REG_TX_MODULATION), 0xA5);
        let list = f.borrow().reg(REG_RETENTION_LIST);
        assert!(block_on(d.agc_reset()).is_err());
        assert_eq!(f.borrow().reg(REG_RETENTION_LIST), list);
        // Back again.
        f.borrow_mut().silent = None;
        assert_eq!(block_on(d.configure(&modem())), Ok(()));
    }
}

#[test]
fn a_busy_line_that_never_falls_counts_as_no_answer() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    f.borrow_mut().busy_stuck = true;
    let e = block_on(d.configure(&modem())).unwrap_err();
    assert_eq!(e, Error::BusyTimeout);
    assert_eq!(Dut::error_health(&e), ChipHealth::NoAnswer);
}

/// The length of the last transmit stays in a chip that does not hear the one for RX. It must be sent
/// again, not taken for set: the receiver would drop every longer frame.
#[test]
fn a_receive_length_the_chip_did_not_hear_is_sent_again() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    let lengths = |f: &Shared| {
        let fk = f.borrow();
        let sent = fk.log.iter().filter(|w| w[0] == SET_PACKET_PARAMS);
        sent.map(|w| w[4]).collect::<Vec<_>>()
    };
    for silent in [0x00, 0xFF] {
        block_on(d.start_tx(&[1, 2, 3])).unwrap();
        f.borrow_mut().log.clear();
        f.borrow_mut().silent = Some(silent);
        let e = Err(Error::NoAnswer(silent));
        assert_eq!(block_on(d.start_rx_continuous()), e);
        assert_eq!(lengths(&f), [0xFF, 0xFF], "asked twice");
        assert!(!f.borrow().opcodes().contains(&SET_RX));
        f.borrow_mut().silent = None;
        block_on(d.start_rx_duty_cycle(&WIN)).unwrap();
        assert_eq!(lengths(&f), [0xFF; 3]);
        // Known now, so not sent again.
        block_on(d.start_rx_continuous()).unwrap();
        assert_eq!(lengths(&f), [0xFF; 3]);
    }
}

/// A bus stuck at 0x38 reads as the right OCP and as STBY_XOSC, a mode the driver never uses.
#[test]
fn configure_does_not_take_a_stuck_bus_for_the_right_ocp() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    f.borrow_mut().silent = Some(OCP_SX1262);
    let e = block_on(d.configure(&modem())).unwrap_err();
    assert_eq!(e, Error::NoAnswer(OCP_SX1262));
    assert_eq!(Dut::error_health(&e), ChipHealth::NoAnswer);
    assert_eq!(d.config(), None);
    f.borrow_mut().silent = None;
    assert_eq!(block_on(d.configure(&modem())), Ok(()));
}

#[test]
fn a_silent_chip_reports_no_irq_and_no_cad_result() {
    for silent in [0x00, 0xFF] {
        let f = Fake::sx1262();
        let mut d = ready(&f);
        block_on(d.start_rx_continuous()).unwrap();
        f.borrow_mut().irq = IRQ_RX_DONE;
        f.borrow_mut().silent = Some(silent);
        assert_eq!(block_on(d.take_irq()), Err(Error::NoAnswer(silent)));
        // Nor does the channel pass for idle.
        assert_eq!(block_on(d.irq_status()), Err(Error::NoAnswer(silent)));
        f.borrow_mut().cad_result = Some(false);
        assert_eq!(
            block_on(d.cad(&cad_params_for(&modem()))),
            Err(Error::NoAnswer(silent))
        );
    }
}

#[test]
fn an_irq_is_taken_whatever_the_status_byte_says() {
    let f = Fake::sx1262();
    let mut d = ready(&f);
    block_on(d.start_tx(&[1])).unwrap();
    f.borrow_mut().status = 0xFF;
    f.borrow_mut().irq = IRQ_TX_DONE;
    assert_eq!(block_on(d.take_irq()), Ok(Irq::TX_DONE));
    assert_eq!(block_on(d.take_irq()), Err(Error::NoAnswer(0xFF)));
    // The status byte of a chip in RX, as read on hardware.
    f.borrow_mut().status = 0xD2;
    assert_eq!(block_on(d.take_irq()), Ok(Irq::empty()));
}

/// A reset loses everything the chip was told. The service's recovery (probe, init, configure)
/// sends all of it again, whatever the driver remembers from before: the same commands as on a
/// driver that has just been made, through a listen-before-talk send and duty-cycled RX.
#[test]
fn a_chip_reset_sets_everything_again() {
    let sends = |f: &Shared, d: &mut Dut| {
        f.borrow_mut().cad_result = Some(false);
        f.borrow_mut().log.clear();
        block_on(async {
            d.probe().await.unwrap();
            d.init(&HW).await.unwrap();
            d.set_rx_boosted(false).await.unwrap();
            d.configure(&modem()).await.unwrap();
            d.start_rx_continuous().await.unwrap();
            let p = cad_params_for(&modem());
            assert_eq!(d.cad_then_tx(&p, &[1, 2, 3]).await, Ok(CadTx::Started));
            f.borrow_mut().irq = IRQ_TX_DONE;
            assert_eq!(d.take_irq().await, Ok(Irq::TX_DONE));
            assert_eq!(d.start_rx_duty_cycle(&WIN).await, Ok(true));
        });
        f.borrow().log.clone()
    };
    let fresh = Fake::sx1262();
    let want = sends(&fresh, &mut dut(&fresh));

    let p = cad_params_for(&modem());
    for busy_timeout in [false, true] {
        let old = Fake::sx1262();
        let mut d = ready(&old);
        // Left cycling, or in the middle of a failed listen-before-talk send.
        block_on(d.set_rx_boosted(false)).unwrap();
        if busy_timeout {
            old.borrow_mut().cad_result = Some(false);
            old.borrow_mut().stall_after = std::vec![SET_CAD, SET_STANDBY];
            assert_eq!(
                block_on(d.cad_then_tx(&p, &[1, 2, 3, 4])),
                Err(Error::BusyTimeout)
            );
        } else {
            assert_eq!(block_on(d.start_rx_duty_cycle(&WIN)), Ok(true));
        }
        // The chip after its reset, with only the driver carried over.
        *old.borrow_mut() = Fake::sx1262().take();
        assert_eq!(sends(&old, &mut d), want, "busy timeout: {busy_timeout}");
    }
}

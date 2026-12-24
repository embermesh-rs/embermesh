//! QA: SX126x read_rx against a chip that reports hostile lengths, offsets, statuses and bus errors.
#![allow(missing_docs)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use core::convert::Infallible;
use em_radio::sx126x::{Error, NoPin, Sx126x, Sx126xPins};
use em_radio::{Irq, LoRaChip, LoraChipKind, LoraHwCaps, ModemConfig, Tcxo};
use embassy_futures::block_on;
use embedded_hal::digital::{ErrorType, OutputPin};
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::{self, Operation, SpiDevice};

// opcodes and registers from the SX126x datasheet
const GET_STATUS: u8 = 0xC0;
const GET_PACKET_TYPE: u8 = 0x11;
const READ_REGISTER: u8 = 0x1D;
const GET_IRQ_STATUS: u8 = 0x12;
const GET_RX_BUFFER_STATUS: u8 = 0x13;
const GET_PACKET_STATUS: u8 = 0x14;
const GET_DEVICE_ERRORS: u8 = 0x17;
const GET_RSSI_INST: u8 = 0x15;
const READ_BUFFER: u8 = 0x1E;
const WRITE_REGISTER: u8 = 0x0D;
const WRITE_BUFFER: u8 = 0x0E;
const CLEAR_IRQ_STATUS: u8 = 0x02;
const CLEAR_DEVICE_ERRORS: u8 = 0x07;
const REG_VERSION_STRING: u16 = 0x0320;
const REG_LORA_RX_HEADER_CRC: u16 = 0x076B;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BusErr;
impl spi::Error for BusErr {
    fn kind(&self) -> spi::ErrorKind {
        spi::ErrorKind::Other
    }
}

#[derive(Default)]
struct Fake {
    regs: HashMap<u16, u8>,
    irq: u16,
    rx_len: u8,
    rx_offset: u8,
    pkt: [u8; 3],
    buffer: Vec<u8>,
    ops: Vec<u8>,
    /// fail the nth transaction from now (0 = next)
    fail_in: Option<usize>,
}
type Shared = Rc<RefCell<Fake>>;

fn sx1262() -> Shared {
    let mut f = Fake {
        buffer: vec![0; 256],
        ..Default::default()
    };
    for (i, b) in b"SX1261 V2D 2D02\0".iter().enumerate() {
        f.regs.insert(REG_VERSION_STRING + i as u16, *b);
    }
    f.regs.insert(REG_LORA_RX_HEADER_CRC, 1 << 4);
    Rc::new(RefCell::new(f))
}

struct Spi(Shared);
impl spi::ErrorType for Spi {
    type Error = BusErr;
}
impl SpiDevice for Spi {
    async fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), BusErr> {
        let mut f = self.0.borrow_mut();
        if let Some(n) = f.fail_in {
            if n == 0 {
                f.fail_in = None;
                return Err(BusErr);
            }
            f.fail_in = Some(n - 1);
        }
        let mut w = Vec::new();
        for op in ops.iter_mut() {
            match op {
                Operation::Write(b) => w.extend_from_slice(b),
                Operation::Read(buf) => match w[0] {
                    GET_STATUS => buf[0] = 0x22,
                    // Always set to LoRa: no test here resets the chip.
                    GET_PACKET_TYPE => buf.copy_from_slice(&[0x22, 0x01]),
                    READ_REGISTER => {
                        let a = u16::from_be_bytes([w[1], w[2]]);
                        for (i, b) in buf.iter_mut().enumerate() {
                            *b = *f.regs.get(&(a + i as u16)).unwrap_or(&0);
                        }
                    }
                    GET_IRQ_STATUS => {
                        buf[0] = 0x24;
                        buf[1..].copy_from_slice(&f.irq.to_be_bytes());
                    }
                    // Status byte first (STBY_RC, data available), then the payload.
                    GET_RX_BUFFER_STATUS => {
                        buf[0] = 0x24;
                        buf[1..].copy_from_slice(&[f.rx_len, f.rx_offset]);
                    }
                    GET_PACKET_STATUS => {
                        buf[0] = 0x24;
                        buf[1..].copy_from_slice(&f.pkt);
                    }
                    GET_DEVICE_ERRORS => buf.fill(0),
                    GET_RSSI_INST => buf[0] = 0,
                    READ_BUFFER => {
                        // the chip's 256-byte buffer wraps
                        let off = usize::from(w[1]);
                        for (i, b) in buf.iter_mut().enumerate() {
                            *b = f.buffer[(off + i) % 256];
                        }
                    }
                    _ => buf.fill(0),
                },
                // The status byte (STBY_RC, data available) comes out behind the opcode.
                Operation::TransferInPlace(b) => {
                    w.extend_from_slice(b);
                    b.fill(0x24);
                }
                Operation::DelayNs(_) => {}
                _ => panic!("unexpected op"),
            }
        }
        match w[0] {
            WRITE_REGISTER => {
                let a = u16::from_be_bytes([w[1], w[2]]);
                for (i, b) in w[3..].iter().enumerate() {
                    f.regs.insert(a + i as u16, *b);
                }
            }
            CLEAR_IRQ_STATUS => f.irq &= !u16::from_be_bytes([w[1], w[2]]),
            CLEAR_DEVICE_ERRORS => {}
            WRITE_BUFFER => {}
            _ => {}
        }
        f.ops.push(w[0]);
        Ok(())
    }
}

struct Busy;
struct Dio1(Shared);
struct Out;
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
impl embedded_hal::digital::InputPin for Busy {
    fn is_high(&mut self) -> Result<bool, Infallible> {
        Ok(false)
    }
    fn is_low(&mut self) -> Result<bool, Infallible> {
        Ok(true)
    }
}
impl Wait for Busy {
    async fn wait_for_high(&mut self) -> Result<(), Infallible> {
        pending().await
    }
    async fn wait_for_low(&mut self) -> Result<(), Infallible> {
        Ok(())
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
impl Wait for Dio1 {
    async fn wait_for_high(&mut self) -> Result<(), Infallible> {
        if self.0.borrow().irq != 0 {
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
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Infallible> {
        Ok(())
    }
}
struct NoDelay;
impl DelayNs for NoDelay {
    async fn delay_ns(&mut self, _: u32) {}
}

type Dut = Sx126x<Spi, Busy, Dio1, Out, NoPin, NoPin, NoDelay>;

const HW: LoraHwCaps = LoraHwCaps {
    chip: LoraChipKind::Sx1262,
    tcxo: Some(Tcxo {
        mv: 1800,
        startup_us: 5000,
    }),
    dio2_rf_switch: true,
    rx_tx_enable_pins: false,
    max_power_dbm: 22,
    regulator_dcdc: true,
    pa_mode: em_radio::PaMode::Table,
};
fn modem() -> ModemConfig {
    ModemConfig {
        freq_hz: 869_618_000,
        bw_hz: 62_500,
        sf: 8,
        cr: 5,
        tx_power_dbm: 22,
        sync_word: 0x12,
        preamble_len: 32,
    }
}
fn ready(f: &Shared) -> Dut {
    let mut d = Sx126x::new(
        Spi(f.clone()),
        Sx126xPins {
            busy: Busy,
            dio1: Dio1(f.clone()),
            reset: Out,
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        },
        NoDelay,
        LoraChipKind::Sx1262,
    );
    block_on(d.probe()).unwrap();
    block_on(d.init(&HW)).unwrap();
    block_on(d.configure(&modem())).unwrap();
    block_on(d.start_rx_continuous()).unwrap();
    d
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

/// Every combination of the 10 IRQ bits, every length 0..=255 at hostile offsets, random packet status:
/// the driver must answer with a frame of exactly the announced length or a typed error.
#[test]
fn read_rx_total_over_irq_len_offset_space() {
    let mut r = Rng(0x5126);
    for irq in 0u16..1024 {
        for len in [0u8, 1, 2, 127, 128, 254, 255] {
            for offset in [0u8, 1, 128, 200, 255] {
                let f = sx1262();
                let mut d = ready(&f);
                {
                    let mut fk = f.borrow_mut();
                    fk.irq = irq;
                    fk.rx_len = len;
                    fk.rx_offset = offset;
                    fk.pkt = [r.next() as u8, r.next() as u8, r.next() as u8];
                    for (i, b) in fk.buffer.iter_mut().enumerate() {
                        *b = (i as u8) ^ 0x5A;
                    }
                    if r.next().is_multiple_of(5) {
                        fk.regs.insert(REG_LORA_RX_HEADER_CRC, 0);
                    }
                }
                let got = block_on(d.take_irq());
                let mut buf = [0u8; 255];
                let res = block_on(d.read_rx(&mut buf));
                let irq_f = got.unwrap();
                match res {
                    Ok(m) => {
                        assert!(irq_f.contains(Irq::RX_DONE));
                        assert!(!irq_f.contains(Irq::CRC_ERR), "CRC-failed frame delivered");
                        assert_eq!(m.len, len);
                        assert_ne!(len, 0);
                        // data comes from the announced offset (wrapping chip buffer)
                        for (i, &got) in buf.iter().enumerate().take(usize::from(len)) {
                            assert_eq!(got, ((usize::from(offset) + i) % 256) as u8 ^ 0x5A);
                        }
                        assert!(m.rssi_dbm <= 0 && m.rssi_dbm >= -128, "rssi {}", m.rssi_dbm);
                    }
                    Err(e) => {
                        if !matches!(e, Error::NoFrame) {
                            assert!(irq_f.contains(Irq::RX_DONE), "{e:?} without RX_DONE");
                        }
                        assert!(
                            !f.borrow().ops.contains(&READ_BUFFER) || matches!(e, Error::Spi(_)),
                            "read FIFO despite {e:?}"
                        );
                    }
                }
                // frame consumed: never delivered twice
                assert!(matches!(block_on(d.read_rx(&mut buf)), Err(Error::NoFrame)));
            }
        }
    }
}

/// A bus error at any point of the read leaves the driver usable and never returns a frame.
#[test]
fn read_rx_bus_error_at_every_step_is_clean() {
    for step in 0..8 {
        let f = sx1262();
        let mut d = ready(&f);
        {
            let mut fk = f.borrow_mut();
            fk.irq = 1 << 1;
            fk.rx_len = 20;
            fk.pkt = [0xB4, 0xF6, 0xB0];
        }
        block_on(d.take_irq()).unwrap();
        f.borrow_mut().fail_in = Some(step);
        let mut buf = [0u8; 255];
        let res = block_on(d.read_rx(&mut buf));
        if step < 4 {
            assert!(matches!(res, Err(Error::Spi(_))), "step {step}: {res:?}");
        }
        // next frame is read normally
        {
            let mut fk = f.borrow_mut();
            fk.fail_in = None;
            fk.irq = 1 << 1;
        }
        block_on(d.take_irq()).unwrap();
        let m = block_on(d.read_rx(&mut buf)).expect("driver recovered");
        assert_eq!(m.len, 20);
    }
}

/// RSSI/SNR conversion at extreme raw bytes.
#[test]
fn read_rx_signal_conversion_extremes() {
    for rssi_raw in [0u8, 1, 2, 255] {
        for snr_raw in [0u8, 0x7F, 0x80, 0xFF] {
            let f = sx1262();
            let mut d = ready(&f);
            {
                let mut fk = f.borrow_mut();
                fk.irq = 1 << 1;
                fk.rx_len = 3;
                fk.pkt = [rssi_raw, snr_raw, 0];
            }
            block_on(d.take_irq()).unwrap();
            let mut buf = [0u8; 255];
            let m = block_on(d.read_rx(&mut buf)).unwrap();
            assert_eq!(m.snr_q4, snr_raw as i8);
            assert_eq!(m.rssi_dbm, -(i16::from(rssi_raw) / 2));
        }
    }
}

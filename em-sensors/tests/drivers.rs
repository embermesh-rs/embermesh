//! Driver tests against a fake I2C bus.
//!
//! `FakeI2c` holds one register-level model per address (a BME680 register
//! file with pairwise writes and auto-incrementing reads, or an SHTC3 command
//! model that NACKs while asleep), NACKs every other address, logs every
//! transfer and rejects writes longer than 16 bytes. `FakeDelay` logs every
//! wait into the same log, so the tests check the order of bus traffic and
//! waits.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use embassy_futures::block_on;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::{self, ErrorKind, ErrorType, I2c, NoAcknowledgeSource, Operation};

use em_sensors::bme680::{self, Bme680, Variant};
use em_sensors::{Error, shtc3};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ev {
    Write(u8, Vec<u8>),
    Read(u8, usize),
    Nack(u8),
    DelayNs(u64),
}

type Log = Rc<RefCell<Vec<Ev>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Nack;

impl i2c::Error for Nack {
    fn kind(&self) -> ErrorKind {
        ErrorKind::NoAcknowledge(NoAcknowledgeSource::Address)
    }
}

struct BmeModel {
    regs: [u8; 256],
    ptr: u8,
}

struct ShtModel {
    awake: bool,
    id: u16,
    meas: [u8; 6],
    /// Bytes the next read returns, set by the last command.
    pending: Vec<u8>,
}

enum Dev {
    Bme(Box<BmeModel>),
    Sht(ShtModel),
}

struct FakeI2c {
    devs: HashMap<u8, Dev>,
    log: Log,
}

impl ErrorType for FakeI2c {
    type Error = Nack;
}

impl FakeI2c {
    fn new(log: &Log) -> Self {
        FakeI2c {
            devs: HashMap::new(),
            log: log.clone(),
        }
    }

    fn nack(&self, addr: u8) -> Result<(), Nack> {
        self.log.borrow_mut().push(Ev::Nack(addr));
        Err(Nack)
    }

    fn write(&mut self, addr: u8, bytes: &[u8]) -> Result<(), Nack> {
        assert!(bytes.len() <= 16, "write of {} bytes", bytes.len());
        match self.devs.get_mut(&addr) {
            None => return self.nack(addr),
            Some(Dev::Bme(m)) => {
                if bytes.len() == 1 {
                    m.ptr = bytes[0];
                } else {
                    assert!(
                        bytes.len().is_multiple_of(2),
                        "BME680 writes are reg/value pairs"
                    );
                    for pair in bytes.chunks(2) {
                        m.regs[usize::from(pair[0])] = pair[1];
                    }
                }
            }
            Some(Dev::Sht(m)) => {
                assert_eq!(bytes.len(), 2, "SHTC3 commands are 16 bits");
                let cmd = u16::from_be_bytes([bytes[0], bytes[1]]);
                if !m.awake && cmd != shtc3::CMD_WAKEUP {
                    return self.nack(addr);
                }
                match cmd {
                    shtc3::CMD_WAKEUP => m.awake = true,
                    shtc3::CMD_SLEEP => m.awake = false,
                    shtc3::CMD_READ_ID => {
                        let [a, b] = m.id.to_be_bytes();
                        m.pending = vec![a, b, shtc3::crc8(&[a, b])];
                    }
                    shtc3::CMD_MEASURE_T_FIRST => m.pending = m.meas.to_vec(),
                    other => panic!("unexpected SHTC3 command {other:#06x}"),
                }
            }
        }
        self.log.borrow_mut().push(Ev::Write(addr, bytes.to_vec()));
        Ok(())
    }

    fn read(&mut self, addr: u8, buf: &mut [u8]) -> Result<(), Nack> {
        match self.devs.get_mut(&addr) {
            None => return self.nack(addr),
            Some(Dev::Bme(m)) => {
                for b in buf.iter_mut() {
                    *b = m.regs[usize::from(m.ptr)];
                    m.ptr = m.ptr.wrapping_add(1);
                }
            }
            Some(Dev::Sht(m)) => {
                if !m.awake {
                    return self.nack(addr);
                }
                assert_eq!(buf.len(), m.pending.len(), "read length");
                buf.copy_from_slice(&m.pending);
                m.pending.clear();
            }
        }
        self.log.borrow_mut().push(Ev::Read(addr, buf.len()));
        Ok(())
    }
}

impl I2c for FakeI2c {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), Self::Error> {
        for op in operations {
            match op {
                Operation::Write(bytes) => self.write(address, bytes)?,
                Operation::Read(buf) => self.read(address, buf)?,
            }
        }
        Ok(())
    }
}

struct FakeDelay {
    total_ns: u64,
    log: Log,
}

impl FakeDelay {
    fn new(log: &Log) -> Self {
        FakeDelay {
            total_ns: 0,
            log: log.clone(),
        }
    }
}

impl DelayNs for FakeDelay {
    async fn delay_ns(&mut self, ns: u32) {
        self.total_ns += u64::from(ns);
        let mut log = self.log.borrow_mut();
        // delay_us/delay_ms may split one wait into several calls; merge them.
        if let Some(Ev::DelayNs(prev)) = log.last_mut() {
            *prev += u64::from(ns);
        } else {
            log.push(Ev::DelayNs(u64::from(ns)));
        }
    }
}

fn setup() -> (Log, FakeI2c, FakeDelay) {
    let log: Log = Rc::default();
    let i2c = FakeI2c::new(&log);
    let d = FakeDelay::new(&log);
    (log, i2c, d)
}

fn sht_frame(t: u16, rh: u16) -> [u8; 6] {
    let [t0, t1] = t.to_be_bytes();
    let [h0, h1] = rh.to_be_bytes();
    [
        t0,
        t1,
        shtc3::crc8(&[t0, t1]),
        h0,
        h1,
        shtc3::crc8(&[h0, h1]),
    ]
}

fn add_sht(i2c: &mut FakeI2c, id: u16, meas: [u8; 6]) {
    i2c.devs.insert(
        shtc3::ADDR,
        Dev::Sht(ShtModel {
            awake: false,
            id,
            meas,
            pending: Vec::new(),
        }),
    );
}

const SHT: u8 = shtc3::ADDR;
const WAKE: [u8; 2] = [0x35, 0x17];
const SLEEP: [u8; 2] = [0xB0, 0x98];

// ---- SHTC3 -----------------------------------------------------------------

#[test]
fn shtc3_probe_sequence() {
    let (log, mut i2c, mut d) = setup();
    add_sht(&mut i2c, 0x0887, [0; 6]);
    assert_eq!(block_on(shtc3::probe(&mut i2c, &mut d)), Ok(()));
    assert_eq!(
        *log.borrow(),
        [
            Ev::Write(SHT, WAKE.to_vec()),
            Ev::DelayNs(240_000),
            Ev::Write(SHT, vec![0xEF, 0xC8]),
            Ev::Read(SHT, 3),
            Ev::Write(SHT, SLEEP.to_vec()),
        ]
    );
}

#[test]
fn shtc3_measure_sequence_and_value() {
    let (log, mut i2c, mut d) = setup();
    add_sht(&mut i2c, 0x0807, sht_frame(0x8000, 0x8000));
    let r = block_on(shtc3::measure(&mut i2c, &mut d)).unwrap();
    assert_eq!(
        r,
        shtc3::Shtc3Reading {
            temperature_c: 42.5,
            humidity_pct: 50.0
        }
    );
    assert_eq!(
        *log.borrow(),
        [
            Ev::Write(SHT, WAKE.to_vec()),
            Ev::DelayNs(240_000),
            Ev::Write(SHT, vec![0x78, 0x66]),
            Ev::DelayNs(13_000_000),
            Ev::Read(SHT, 6),
            Ev::Write(SHT, SLEEP.to_vec()),
        ]
    );
    // It sleeps afterwards, so a second measurement wakes it again.
    assert!(block_on(shtc3::measure(&mut i2c, &mut d)).is_ok());
}

#[test]
fn shtc3_absent_is_i2c_error() {
    let (log, mut i2c, mut d) = setup();
    assert_eq!(
        block_on(shtc3::probe(&mut i2c, &mut d)),
        Err(Error::I2c(Nack))
    );
    assert_eq!(
        block_on(shtc3::measure(&mut i2c, &mut d)),
        Err(Error::I2c(Nack))
    );
    assert_eq!(*log.borrow(), [Ev::Nack(SHT), Ev::Nack(SHT)]);
    assert_eq!(d.total_ns, 0);
}

#[test]
fn shtc3_wrong_id_is_wrong_chip_and_sleeps() {
    let (log, mut i2c, mut d) = setup();
    add_sht(&mut i2c, 0x1234, [0; 6]);
    assert_eq!(
        block_on(shtc3::probe(&mut i2c, &mut d)),
        Err(Error::WrongChip)
    );
    assert_eq!(log.borrow().last(), Some(&Ev::Write(SHT, SLEEP.to_vec())));
}

#[test]
fn shtc3_measure_crc_error_still_sleeps() {
    let (log, mut i2c, mut d) = setup();
    let mut frame = sht_frame(0x6000, 0x7000);
    frame[5] ^= 0xFF;
    add_sht(&mut i2c, 0x0807, frame);
    assert_eq!(block_on(shtc3::measure(&mut i2c, &mut d)), Err(Error::Crc));
    assert_eq!(log.borrow().last(), Some(&Ev::Write(SHT, SLEEP.to_vec())));
}

// ---- BME680 ----------------------------------------------------------------

/// Calibration blocks with every byte distinct so offsets matter.
fn calib_blocks() -> ([u8; 23], [u8; 14], [u8; 5]) {
    let mut c1 = [0u8; 23];
    let mut c2 = [0u8; 14];
    let mut c3 = [0u8; 5];
    for (i, b) in c1.iter_mut().chain(&mut c2).chain(&mut c3).enumerate() {
        *b = (i as u8).wrapping_mul(37).wrapping_add(11);
    }
    // A plausible temperature/pressure core so the compensated values are
    // ordinary numbers: T1 (idx 31..32), T2 (0..1), P1 (4..5).
    c2[8..10].copy_from_slice(&26148u16.to_le_bytes());
    c1[0..2].copy_from_slice(&26371i16.to_le_bytes());
    c1[4..6].copy_from_slice(&36634u16.to_le_bytes());
    (c1, c2, c3)
}

const FIELD: [u8; 17] = [
    0x80, 0x00, 0x51, 0x2C, 0x70, 0x79, 0xA0, 0x30, 0x66, 0x2B, 0, 0, 0, 0x9C, 0xB5, 0x41, 0x6A,
];

fn bme_model(variant_id: u8, new_data: bool) -> BmeModel {
    let (c1, c2, c3) = calib_blocks();
    let mut regs = [0u8; 256];
    regs[0x8A..0x8A + 23].copy_from_slice(&c1);
    regs[0xE1..0xE1 + 14].copy_from_slice(&c2);
    regs[0x00..5].copy_from_slice(&c3);
    regs[0xD0] = bme680::CHIP_ID;
    regs[0xF0] = variant_id;
    let mut field = FIELD;
    if !new_data {
        field[0] = 0;
    }
    regs[0x1D..0x1D + 17].copy_from_slice(&field);
    BmeModel { regs, ptr: 0 }
}

fn expected_calib() -> bme680::Calib {
    let (c1, c2, c3) = calib_blocks();
    bme680::parse_calib(&c1, &c2, &c3)
}

#[test]
fn bme680_nack_at_0x76_then_found_at_0x77() {
    let (log, mut i2c, mut d) = setup();
    i2c.devs
        .insert(0x77, Dev::Bme(Box::new(bme_model(0, true))));
    let s = block_on(Bme680::probe(&mut i2c, &mut d)).unwrap();
    assert_eq!(s.addr, 0x77);
    assert_eq!(s.variant, Variant::Bme680);
    assert_eq!(*s.calib(), expected_calib());
    assert_eq!(
        *log.borrow(),
        [
            Ev::Nack(0x76),
            Ev::Write(0x77, vec![0xD0]),
            Ev::Read(0x77, 1),
            Ev::Write(0x77, vec![0xE0, 0xB6]),
            Ev::DelayNs(10_000_000),
            Ev::Write(0x77, vec![0xD0]),
            Ev::Read(0x77, 1),
            Ev::Write(0x77, vec![0xF0]),
            Ev::Read(0x77, 1),
            Ev::Write(0x77, vec![0x8A]),
            Ev::Read(0x77, 23),
            Ev::Write(0x77, vec![0xE1]),
            Ev::Read(0x77, 14),
            Ev::Write(0x77, vec![0x00]),
            Ev::Read(0x77, 5),
        ]
    );
}

#[test]
fn bme688_variant_at_0x76() {
    let (_log, mut i2c, mut d) = setup();
    i2c.devs
        .insert(0x76, Dev::Bme(Box::new(bme_model(1, true))));
    let s = block_on(Bme680::probe(&mut i2c, &mut d)).unwrap();
    assert_eq!((s.addr, s.variant), (0x76, Variant::Bme688));
}

#[test]
fn bme680_wrong_chip_id() {
    let (log, mut i2c, mut d) = setup();
    let mut m = bme_model(0, true);
    m.regs[0xD0] = 0x58; // a BMP280
    i2c.devs.insert(0x76, Dev::Bme(Box::new(m)));
    assert_eq!(
        block_on(Bme680::probe(&mut i2c, &mut d)).unwrap_err(),
        Error::WrongChip
    );
    // The foreign chip is never written to (no soft reset).
    assert!(
        !log.borrow()
            .iter()
            .any(|e| matches!(e, Ev::Write(0x76, w) if w.len() > 1))
    );
}

#[test]
fn bme680_foreign_chip_at_0x76_bme_at_0x77() {
    let (_log, mut i2c, mut d) = setup();
    let mut m = bme_model(0, true);
    m.regs[0xD0] = 0x60; // a BME280
    i2c.devs.insert(0x76, Dev::Bme(Box::new(m)));
    i2c.devs
        .insert(0x77, Dev::Bme(Box::new(bme_model(0, true))));
    assert_eq!(
        block_on(Bme680::probe(&mut i2c, &mut d)).unwrap().addr,
        0x77
    );
}

#[test]
fn bme680_absent_is_i2c_error() {
    let (log, mut i2c, mut d) = setup();
    assert_eq!(
        block_on(Bme680::probe(&mut i2c, &mut d)).unwrap_err(),
        Error::I2c(Nack)
    );
    assert_eq!(*log.borrow(), [Ev::Nack(0x76), Ev::Nack(0x77)]);
}

fn measure_writes(addr: u8, res_heat: u8, ctrl_gas_1: u8) -> Vec<Ev> {
    [
        [0x72, 0x01], // ctrl_hum: H x1
        [0x74, 0x54], // ctrl_meas: T x2 (2 << 5), P x16 (5 << 2), sleep
        [0x75, 0x00], // config: IIR off
        [0x64, 0x65], // gas_wait_0: 150 ms
        [0x5A, res_heat],
        [0x71, ctrl_gas_1],
        [0x74, 0x55], // ctrl_meas: forced
    ]
    .into_iter()
    .map(|w| Ev::Write(addr, w.to_vec()))
    .collect()
}

fn probed(
    i2c: &mut FakeI2c,
    d: &mut FakeDelay,
    log: &Log,
    variant_id: u8,
    new_data: bool,
) -> Bme680 {
    i2c.devs
        .insert(0x76, Dev::Bme(Box::new(bme_model(variant_id, new_data))));
    let s = block_on(Bme680::probe(i2c, d)).unwrap();
    log.borrow_mut().clear();
    s
}

#[test]
fn bme680_measure_sequence_and_value() {
    for (variant_id, variant, run_gas) in [(0, Variant::Bme680, 0x10), (1, Variant::Bme688, 0x20)] {
        let (log, mut i2c, mut d) = setup();
        let s = probed(&mut i2c, &mut d, &log, variant_id, true);
        let r = block_on(s.measure(&mut i2c, &mut d)).unwrap();

        let c = expected_calib();
        let res_heat = bme680::calc_res_heat(320, 25, &c);
        let mut want = measure_writes(0x76, res_heat, run_gas);
        // 42590 us measurement (incl. 1 ms wake-up) + 150 ms heater.
        want.push(Ev::DelayNs(192_590_000));
        want.push(Ev::Write(0x76, vec![0x1D]));
        want.push(Ev::Read(0x76, 17));
        assert_eq!(*log.borrow(), want, "{variant:?}");

        let raw = bme680::parse_field(&FIELD, variant);
        assert_eq!(r, bme680::compensate(&raw, &c, variant));
        // FIELD has valid+stable low gas, valid but unstable high gas.
        assert_eq!(r.gas_ohm.is_some(), variant == Variant::Bme680);
    }
}

#[test]
fn bme680_not_ready_after_five_polls() {
    let (log, mut i2c, mut d) = setup();
    let s = probed(&mut i2c, &mut d, &log, 0, false);
    d.total_ns = 0;
    assert_eq!(block_on(s.measure(&mut i2c, &mut d)), Err(Error::NotReady));
    let log = log.borrow();
    let reads = log.iter().filter(|e| **e == Ev::Read(0x76, 17)).count();
    assert_eq!(reads, 5);
    assert_eq!(d.total_ns, 192_590_000 + 5 * 10_000_000);
}

#[test]
fn bme680_measure_bus_error() {
    let (log, mut i2c, mut d) = setup();
    let s = probed(&mut i2c, &mut d, &log, 0, true);
    i2c.devs.clear();
    assert_eq!(block_on(s.measure(&mut i2c, &mut d)), Err(Error::I2c(Nack)));
}

#[test]
fn two_sensors_share_one_bus() {
    let (_log, mut i2c, mut d) = setup();
    add_sht(&mut i2c, 0x0807, sht_frame(0x6000, 0x7000));
    i2c.devs
        .insert(0x77, Dev::Bme(Box::new(bme_model(0, true))));
    let bme = block_on(Bme680::probe(&mut i2c, &mut d)).unwrap();
    block_on(shtc3::probe(&mut i2c, &mut d)).unwrap();
    assert!(block_on(bme.measure(&mut i2c, &mut d)).is_ok());
    assert!(block_on(shtc3::measure(&mut i2c, &mut d)).is_ok());
}

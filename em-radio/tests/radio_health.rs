//! The radio service with the real SX126x driver, against a chip whose bus sticks or whose supply
//! dips.
#![allow(missing_docs)]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use core::convert::Infallible;
use em_radio::cad::CadConfig;
use em_radio::sx126x::{NoPin, Sx126x, Sx126xPins};
use em_radio::{
    LoraChipKind, LoraHwCaps, ModemConfig, PaMode, RadioEvent, RadioFault, RadioPort, RadioService,
    RadioShared, RadioWake, Tcxo, radio_split,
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

// Opcodes and registers from the SX126x datasheet.
const SET_SLEEP: u8 = 0x84;
const SET_STANDBY: u8 = 0x80;
const SET_TX: u8 = 0x83;
const SET_RX: u8 = 0x82;
const SET_RX_DUTY_CYCLE: u8 = 0x94;
const SET_CAD: u8 = 0xC5;
const SET_PA_CONFIG: u8 = 0x95;
const SET_DIO_IRQ_PARAMS: u8 = 0x08;
const SET_DIO2_AS_RF_SWITCH: u8 = 0x9D;
const SET_DIO3_AS_TCXO: u8 = 0x97;
const SET_RF_FREQUENCY: u8 = 0x86;
const GET_IRQ_STATUS: u8 = 0x12;
const SET_CAD_PARAMS: u8 = 0x88;
const SET_PACKET_TYPE: u8 = 0x8A;
const GET_PACKET_TYPE: u8 = 0x11;
const CLEAR_IRQ_STATUS: u8 = 0x02;
const GET_RX_BUFFER_STATUS: u8 = 0x13;
const GET_PACKET_STATUS: u8 = 0x14;
const GET_RSSI_INST: u8 = 0x15;
const GET_STATUS: u8 = 0xC0;
const READ_REGISTER: u8 = 0x1D;
const WRITE_REGISTER: u8 = 0x0D;
const READ_BUFFER: u8 = 0x1E;
const REG_VERSION_STRING: u16 = 0x0320;
const REG_LORA_RX_HEADER_CRC: u16 = 0x076B;
const REG_OCP: u16 = 0x08E7;
const REG_RX_GAIN: u16 = 0x08AC;
const REG_RETENTION_LIST: u16 = 0x029F;

const IRQ_TX_DONE: u16 = 1;
const IRQ_RX_DONE: u16 = 1 << 1;
const IRQ_HEADER_VALID: u16 = 1 << 4;
const IRQ_CAD_DONE: u16 = 1 << 7;
const IRQ_CAD_DETECTED: u16 = 1 << 8;

/// Transactions within one millisecond of the clock that mean the service spins without end.
const SPIN: u32 = 5_000;

#[derive(Default)]
struct Chip {
    regs: HashMap<u16, u8>,
    /// The arguments of the last command of each kind since the last reset.
    set: HashMap<u8, Vec<u8>>,
    /// Chip mode, bits 6:4 of the status.
    mode: u8,
    irq: u16,
    /// MISO held at this byte, whatever is asked.
    stuck: Option<u8>,
    /// The chip takes no command any more.
    deaf: bool,
    /// MISO sticks at this byte, and DIO1 or the command input die with it if so said, right
    /// before this many further transactions.
    stick_in: Option<(u32, u8, Option<bool>, bool)>,
    /// DIO1 held at this level.
    dio1: Option<bool>,
    /// The supply dips right before this many further transactions.
    dip_in: Option<u32>,
    transactions: u32,
    /// The read of a register or the packet type after this many more comes with a status byte no chip sends.
    bad_status: Option<u32>,
    /// The chip works on the last command: BUSY is high until somebody waits for it.
    working: bool,
    /// Duty cycle: when it began, and its RX and sleep times in us.
    cycle: Option<(u64, u64, u64)>,
    /// A header was received in this RX, which holds a duty-cycled chip awake for the payload.
    header: bool,
    warm_sleeps: u32,
    ocp_reads: u32,
    now: u64,
    in_ms: u32,
    /// SetTx on a chip that was set up in full, and on any other.
    transmits: u32,
    foreign: u32,
    /// The next CADs hear a signal.
    busy: bool,
    /// CADs that may end in TX.
    lbt_cads: u32,
    /// The count of transactions at the last SetTx.
    tx_at: u32,
    /// The low-power TX the last such CAD went into: when it began, and how long the longest took.
    low_power: Option<u64>,
    longest_low_power: u64,
}

impl Chip {
    /// What a reset, by NRESET or by a dip, leaves.
    fn reset(&mut self) {
        self.end_low_power();
        self.set.clear();
        self.regs.clear();
        self.cycle = None;
        self.header = false;
        self.irq = 0;
        self.mode = 2;
        self.regs.insert(REG_OCP, 0x18);
        self.regs.insert(REG_LORA_RX_HEADER_CRC, 1 << 4);
        for (i, b) in b"SX1261 V2D 2D02\0".iter().enumerate() {
            self.regs.insert(REG_VERSION_STRING + i as u16, *b);
        }
    }

    fn end_low_power(&mut self) {
        if let Some(t) = self.low_power.take() {
            let ms = Instant::now().as_millis() - t;
            self.longest_low_power = self.longest_low_power.max(ms);
        }
    }

    /// A sleep with warm start. The retention list holds, as ZephCore's driver relies on, and the
    /// LoRa modem's own registers (0x07xx), as RadioLib documents for `sleep(true)`. Everything
    /// else not on the list is lost here, OCP too: an SX1262 was measured to keep it, so this is
    /// the harder case.
    fn warm_sleep(&mut self) {
        self.warm_sleeps += 1;
        let n = u16::from(*self.regs.get(&REG_RETENTION_LIST).unwrap_or(&0));
        let at = |i: u16| *self.regs.get(&(REG_RETENTION_LIST + i)).unwrap_or(&0);
        let listed: Vec<u16> = (0..n)
            .map(|i| u16::from_be_bytes([at(1 + 2 * i), at(2 + 2 * i)]))
            .collect();
        self.regs.retain(|a, _| {
            listed.contains(a) || matches!(a, 0x029F..=0x02A7 | 0x0320..=0x032F | 0x0700..=0x07FF)
        });
        self.regs.entry(REG_OCP).or_insert(0x18);
    }

    /// Whether the chip is in the sleep phase of its duty cycle: BUSY is then high.
    fn asleep(&mut self) -> bool {
        let Some((from, rx, sleep)) = self.cycle else {
            return false;
        };
        let t = Instant::now().as_micros() - from;
        if t < rx || self.header {
            return false;
        }
        // Once per cycle entry: sleeping again loses nothing more.
        if !self.set.contains_key(&SET_SLEEP) {
            self.warm_sleep();
            self.set.insert(SET_SLEEP, vec![]);
        }
        t % (rx + sleep) >= rx
    }

    fn busy(&mut self) -> bool {
        self.asleep() || self.working
    }

    /// A frame's header arrives, if the chip receives.
    fn header(&mut self) -> bool {
        if self.asleep() || self.mode != 5 || self.header {
            return false;
        }
        self.header = true;
        self.raise(IRQ_HEADER_VALID);
        true
    }

    /// The frame ends. False if the RX it began in was ended meanwhile: the frame is lost.
    fn frame(&mut self) -> bool {
        if !core::mem::take(&mut self.header) {
            return false;
        }
        self.raise(IRQ_RX_DONE);
        // The chip leaves duty cycle for FS; continuous RX goes on.
        if self.cycle.take().is_some() {
            self.mode = 4;
        }
        true
    }

    /// DIO1 follows the IRQs routed to it: none after a reset.
    fn routed(&self) -> u16 {
        self.set
            .get(&SET_DIO_IRQ_PARAMS)
            .map_or(0, |a| self.irq & u16::from_be_bytes([a[2], a[3]]))
    }

    fn raise(&mut self, irq: u16) {
        self.irq |= self
            .set
            .get(&SET_DIO_IRQ_PARAMS)
            .map_or(0, |a| irq & u16::from_be_bytes([a[0], a[1]]));
    }

    fn receiving_as_set_up(&mut self) -> bool {
        self.asleep();
        self.mode == 5 && self.set_up()
    }

    fn set_up(&self) -> bool {
        self.regs[&REG_OCP] == 0x38
            && self.regs.contains_key(&REG_RX_GAIN)
            && self.lora()
            && [
                SET_DIO3_AS_TCXO,
                SET_DIO2_AS_RF_SWITCH,
                SET_DIO_IRQ_PARAMS,
                SET_RF_FREQUENCY,
            ]
            .iter()
            .all(|op| self.set.contains_key(op))
    }

    fn lora(&self) -> bool {
        self.set.get(&SET_PACKET_TYPE).is_some_and(|a| a[0] == 1)
    }

    /// The status byte, or the glitch asked for.
    fn status(&mut self) -> u8 {
        let glitch = self.bad_status == Some(0);
        self.bad_status = self.bad_status.and_then(|n| n.checked_sub(1));
        if glitch { 0xFF } else { self.mode << 4 | 2 }
    }

    fn answer(&mut self, w: &[u8], buf: &mut [u8]) {
        // The status byte comes out behind the opcode; commands read here with a NOP after it
        // have had it already.
        let status = if w == [GET_PACKET_TYPE] {
            self.status()
        } else {
            self.mode << 4 | 2
        };
        let mut out = Vec::new();
        if w.len() == 1 {
            out.push(status);
        }
        match w[0] {
            GET_IRQ_STATUS => out.extend(self.irq.to_be_bytes()),
            GET_PACKET_TYPE => out.push(self.lora().into()),
            GET_RX_BUFFER_STATUS => out.extend([4, 0]),
            GET_PACKET_STATUS => out.extend([160, 40, 160]),
            GET_RSSI_INST => out.push(220),
            READ_REGISTER => {
                let a = u16::from_be_bytes([w[1], w[2]]);
                out.extend((0..buf.len()).map(|i| *self.regs.get(&(a + i as u16)).unwrap_or(&0)));
            }
            READ_BUFFER => out.extend([1, 2, 3, 4]),
            GET_STATUS => {}
            _ => out.resize(buf.len(), 0),
        }
        buf.copy_from_slice(&out[..buf.len()]);
    }

    fn command(&mut self, w: &[u8]) {
        match w[0] {
            SET_STANDBY | SET_SLEEP | SET_RX | SET_RX_DUTY_CYCLE | SET_CAD | SET_TX => {
                self.end_low_power();
                self.cycle = None;
                self.header = false;
                self.mode = 2;
            }
            _ => {}
        }
        match w[0] {
            SET_SLEEP => self.warm_sleep(),
            SET_RX => self.mode = 5,
            SET_RX_DUTY_CYCLE => {
                self.mode = 5;
                let us = |b: &[u8]| u64::from(u32::from_be_bytes([0, b[0], b[1], b[2]])) * 125 / 8;
                self.cycle = Some((Instant::now().as_micros(), us(&w[1..4]), us(&w[4..7])));
                self.set.remove(&SET_SLEEP);
            }
            // As measured on an SX1262, from 0x18 and from 0x20.
            SET_PA_CONFIG => {
                self.regs.insert(REG_OCP, 0x38);
            }
            SET_CAD => {
                self.raise(IRQ_CAD_DONE);
                if self.busy {
                    self.raise(IRQ_CAD_DETECTED);
                }
                // The exit into TX, which a reset forgets.
                if self.set.get(&SET_CAD_PARAMS).is_some_and(|a| a[3] == 0x10) {
                    self.lbt_cads += 1;
                    if !self.busy {
                        self.low_power = Some(Instant::now().as_millis());
                        self.mode = 6;
                    }
                }
            }
            SET_TX => {
                self.tx_at = self.transactions;
                if self.set_up() {
                    self.transmits += 1;
                } else {
                    self.foreign += 1;
                }
                self.mode = 6;
                self.raise(IRQ_TX_DONE);
            }
            CLEAR_IRQ_STATUS => self.irq &= !u16::from_be_bytes([w[1], w[2]]),
            WRITE_REGISTER => {
                let a = u16::from_be_bytes([w[1], w[2]]);
                for (i, b) in w[3..].iter().enumerate() {
                    self.regs.insert(a + i as u16, *b);
                }
            }
            _ => {}
        }
        self.set.insert(w[0], w[1..].to_vec());
    }
}

type Shared = Rc<RefCell<Chip>>;

struct Spi(Shared);
impl spi::ErrorType for Spi {
    type Error = Infallible;
}
impl SpiDevice for Spi {
    // Never yields: a service that spins must stop by itself.
    async fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), Infallible> {
        let mut c = self.0.borrow_mut();
        let now = Instant::now().as_millis();
        if c.now != now {
            c.now = now;
            c.in_ms = 0;
        }
        c.in_ms += 1;
        assert!(
            c.in_ms < SPIN,
            "the service spins: stuck {:02x?}, DIO1 {:?}, set {:?}",
            c.stuck,
            c.dio1,
            ops
        );
        c.transactions += 1;
        match c.dip_in {
            Some(0) => {
                c.dip_in = None;
                c.reset();
            }
            Some(n) => c.dip_in = Some(n - 1),
            None => {}
        }
        match c.stick_in {
            Some((0, byte, dio1, deaf)) => {
                c.stick_in = None;
                (c.stuck, c.dio1, c.deaf) = (Some(byte), dio1, deaf);
            }
            Some((n, byte, dio1, deaf)) => c.stick_in = Some((n - 1, byte, dio1, deaf)),
            None => {}
        }
        if c.asleep() {
            // NSS wakes the chip into STBY_RC, which ends the cycle; it takes no command yet.
            c.cycle = None;
            c.mode = 2;
            for op in ops.iter_mut() {
                match op {
                    Operation::Read(b) | Operation::TransferInPlace(b) => b.fill(0xFF),
                    _ => {}
                }
            }
            return Ok(());
        }
        let mut w = Vec::new();
        for op in ops.iter_mut() {
            match op {
                Operation::Write(b) => w.extend_from_slice(b),
                Operation::Read(buf) => match c.stuck {
                    Some(b) => buf.fill(b),
                    None => c.answer(&w, buf),
                },
                Operation::TransferInPlace(b) => {
                    w.extend_from_slice(b);
                    let status = c.status();
                    b.fill(c.stuck.unwrap_or(status));
                }
                Operation::DelayNs(_) => {}
                _ => panic!("unexpected SPI operation"),
            }
        }
        if w[..3.min(w.len())] == [READ_REGISTER, 0x08, 0xE7] {
            c.ocp_reads += 1;
        }
        if !c.deaf {
            c.command(&w);
        }
        c.working = true;
        Ok(())
    }
}

struct Busy(Shared);
struct Dio1(Shared);
struct Reset(Shared);
struct Delay;

impl ErrorType for Busy {
    type Error = Infallible;
}
impl ErrorType for Dio1 {
    type Error = Infallible;
}
impl ErrorType for Reset {
    type Error = Infallible;
}
impl InputPin for Busy {
    fn is_high(&mut self) -> Result<bool, Infallible> {
        Ok(self.0.borrow_mut().busy())
    }
    fn is_low(&mut self) -> Result<bool, Infallible> {
        Ok(!self.0.borrow_mut().busy())
    }
}
macro_rules! no_edges {
    () => {
        async fn wait_for_rising_edge(&mut self) -> Result<(), Infallible> {
            core::future::pending().await
        }
        async fn wait_for_falling_edge(&mut self) -> Result<(), Infallible> {
            core::future::pending().await
        }
        async fn wait_for_any_edge(&mut self) -> Result<(), Infallible> {
            core::future::pending().await
        }
    };
}
impl Wait for Busy {
    async fn wait_for_high(&mut self) -> Result<(), Infallible> {
        core::future::pending().await
    }
    async fn wait_for_low(&mut self) -> Result<(), Infallible> {
        core::future::poll_fn(|_| {
            let mut c = self.0.borrow_mut();
            c.working = false;
            if c.busy() {
                core::task::Poll::Pending
            } else {
                core::task::Poll::Ready(Ok(()))
            }
        })
        .await
    }
    no_edges!();
}
impl Wait for Dio1 {
    async fn wait_for_high(&mut self) -> Result<(), Infallible> {
        core::future::poll_fn(|_| {
            let c = self.0.borrow();
            if c.dio1.unwrap_or(c.routed() != 0) {
                core::task::Poll::Ready(Ok(()))
            } else {
                core::task::Poll::Pending
            }
        })
        .await
    }
    async fn wait_for_low(&mut self) -> Result<(), Infallible> {
        core::future::pending().await
    }
    no_edges!();
}
impl OutputPin for Reset {
    fn set_low(&mut self) -> Result<(), Infallible> {
        self.0.borrow_mut().reset();
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Infallible> {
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
    pa_mode: PaMode::Table,
};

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

/// The mock clock is global.
static CLOCK: Mutex<()> = Mutex::new(());

fn clock() -> MutexGuard<'static, ()> {
    CLOCK.lock().unwrap_or_else(|e| e.into_inner())
}

type Service = RadioService<Sx126x<Spi, Busy, Dio1, Reset, NoPin, NoPin, Delay>>;

/// A radio asked to run SF8, with a CAD probe and a chip check every `interval` seconds.
fn rig(duty_cycle: bool, interval: u8) -> (Shared, Service, RadioPort) {
    MockDriver::get().reset();
    let chip = Shared::default();
    let driver = Sx126x::new(
        Spi(chip.clone()),
        Sx126xPins {
            busy: Busy(chip.clone()),
            dio1: Dio1(chip.clone()),
            reset: Reset(chip.clone()),
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        },
        Delay,
        LoraChipKind::Sx1262,
    );
    let shared = Box::leak(Box::new(RadioShared::new(
        &NoWake,
        Box::leak(Box::default()),
    )));
    let (service, port) = radio_split(driver, HW, modem(8), shared);
    let ctl = port.control();
    ctl.set_tx_open(true);
    ctl.set_rx_duty_cycle(duty_cycle);
    ctl.set_cad_config(CadConfig {
        auto: false,
        offset: 0,
        probe_interval_s: interval,
        busycap_pct: 0,
        stored_base: 0,
    });
    ctl.set_modem_config(modem(8));
    (chip, service, port)
}

/// A mesh task that drains, maintains and sends now and then, until `done` or `secs` seconds are
/// over; whether it was done.
async fn live(port: &mut RadioPort, secs: u32, done: impl Fn(&RadioPort) -> bool) -> bool {
    let mut buf = [0u8; MAX_TRANS_UNIT];
    for i in 0..secs * 50 {
        MockDriver::get().advance(Duration::from_millis(20));
        for _ in 0..3 {
            yield_now().await;
        }
        while port.recv_raw(&mut buf).is_some() {}
        port.maintenance(Instant::now().as_millis() as u32);
        if i % 250 == 249 {
            let _ = port.start_send_raw(&[1, 2, 3]);
        }
        let _ = port.take_send_outcome();
        if done(port) {
            return true;
        }
    }
    false
}

fn drive<T>(service: Service, script: impl Future<Output = T>) -> T {
    block_on(async move {
        match select(service.run(), script).await {
            Either::First(never) => match never {},
            Either::Second(out) => out,
        }
    })
}

fn restarted(port: &RadioPort) -> bool {
    port.control().restarts().0 > 0
}

/// Every byte MISO can stick at, some of which look like a sound chip with a frame to read.
#[test]
fn a_bus_stuck_at_any_byte_is_found_out() {
    let _c = clock();
    for byte in 0..=0xFF {
        for duty_cycle in [false, true] {
            for dio1 in [None, Some(false), Some(true)] {
                let (chip, service, mut port) = rig(duty_cycle, 15);
                let what = format!("{byte:#04x}, duty cycle {duty_cycle}, DIO1 {dio1:?}");
                drive(service, async {
                    live(&mut port, 20, |_| false).await;
                    assert!(!restarted(&port) && chip.borrow_mut().receiving_as_set_up());
                    chip.borrow_mut().stuck = Some(byte);
                    chip.borrow_mut().dio1 = dio1;
                    assert!(live(&mut port, 45, restarted).await, "{what}: not noticed");
                    let sent = chip.borrow().transmits;
                    live(&mut port, 10, |_| false).await;
                    assert!(!port.control().in_force(), "{what}");
                    assert!(!port.control().is_busy(), "{what}: the CPU may sleep");
                    assert_eq!(chip.borrow().transmits, sent, "{what}");
                    // The bus works again.
                    chip.borrow_mut().stuck = None;
                    chip.borrow_mut().dio1 = None;
                    let up = live(&mut port, 40, RadioPort::is_in_recv_mode).await;
                    assert!(up && chip.borrow_mut().receiving_as_set_up(), "{what}");
                });
            }
        }
    }
}

/// A chip that a dip resets around a settings change must not go on without what `init` sets.
#[test]
fn a_dip_at_any_point_of_a_settings_change_ends_in_a_full_set_up() {
    let _c = clock();
    for duty_cycle in [false, true] {
        // The dip comes this many failed checks before the change, or `at` transactions into it.
        for (secs_before, steps) in [(0, 60), (3, 1), (16, 1), (22, 1)] {
            for at in 0..steps {
                let (chip, service, mut port) = rig(duty_cycle, 15);
                let what = format!("duty cycle {duty_cycle}, {secs_before} s, {at}");
                drive(service, async {
                    live(&mut port, 32, |_| false).await;
                    chip.borrow_mut().dip_in = Some(at);
                    live(&mut port, secs_before, |_| false).await;
                    port.control().set_modem_config(modem(9));
                    live(&mut port, 45, |_| false).await;
                    assert!(chip.borrow().dip_in.is_none(), "{what}");
                    assert!(chip.borrow_mut().receiving_as_set_up(), "{what}");
                    assert_eq!(port.control().restarts().0, 1, "{what}");
                    assert_eq!(port.control().running_config(), Some(modem(9)));
                });
            }
        }
    }
}

/// SetPaConfig sets OCP, so the dip has to show before that command or by the packet type. Without
/// transmits, and without the CAD probes in half of the runs.
#[test]
fn a_dip_during_a_settings_change_is_found_without_transmits_and_probes() {
    let _c = clock();
    for duty_cycle in [false, true] {
        for interval in [15, 0] {
            for at in 0..60 {
                let (chip, service, mut port) = rig(duty_cycle, interval);
                port.control().set_tx_open(false);
                drive(service, async {
                    live(&mut port, 32, |_| false).await;
                    chip.borrow_mut().dip_in = Some(at);
                    port.control().set_modem_config(modem(9));
                    live(&mut port, 45, |_| false).await;
                    assert!(chip.borrow().dip_in.is_none());
                    assert!(
                        chip.borrow_mut().receiving_as_set_up(),
                        "{at}, duty cycle {duty_cycle}, interval {interval}"
                    );
                });
            }
        }
    }
}

/// A dip during the bring-up that follows an earlier one: what `init` had set by then is gone.
#[test]
fn a_dip_at_any_point_of_a_bring_up_ends_in_a_full_set_up() {
    let _c = clock();
    for interval in [15, 0] {
        for at in 0..90 {
            let (chip, service, mut port) = rig(false, interval);
            port.control().set_tx_open(false);
            chip.borrow_mut().dip_in = Some(at);
            drive(service, async {
                live(&mut port, 45, |_| false).await;
                assert!(chip.borrow().dip_in.is_none());
                assert!(
                    chip.borrow_mut().receiving_as_set_up(),
                    "{at}, interval {interval}"
                );
            });
        }
    }
}

fn start(port: &mut RadioPort, lbt: bool) {
    if lbt {
        port.start_send_raw(&[1, 2, 3]).unwrap();
    } else {
        port.start_send_raw_no_lbt(&[1, 2, 3]).unwrap();
    }
}

/// Hands one frame to the service and gives it `ms`; whether it was reported as sent.
async fn send(port: &mut RadioPort, lbt: bool, ms: u32) -> bool {
    start(port, lbt);
    let mut sent = false;
    for _ in 0..ms {
        for _ in 0..4 {
            yield_now().await;
        }
        sent |= matches!(port.take_send_outcome(), Some(TxOutcome::Sent { .. }));
        MockDriver::get().advance(Duration::from_millis(1));
    }
    sent
}

/// The transactions of a transmit on a sound chip: up to and including SetTx, and in all. A busy
/// channel has no SetTx, which then counts as later than all. `secs` is how long the radio ran before,
/// as in the run it is for: in duty cycle a chip that is awake then is asked once more than one that
/// sleeps.
fn transmit_steps(duty_cycle: bool, secs: u32, lbt: bool, busy: bool) -> (u32, u32) {
    let (chip, service, mut port) = rig(duty_cycle, 15);
    drive(service, async {
        live(&mut port, secs, |_| false).await;
        let before = chip.borrow().transactions;
        chip.borrow_mut().busy = busy;
        send(&mut port, lbt, 50).await;
        let c = chip.borrow();
        let transmits = u32::from(!busy);
        let seen = (c.transmits, c.foreign, c.lbt_cads);
        assert_eq!(seen, (transmits, 0, lbt.into()));
        let set_tx = if busy { u32::MAX } else { c.tx_at - before };
        (set_tx, c.transactions - before)
    })
}

/// A dip at any point of a transmit: with a clear CAD, a busy one and none. Nothing is reported as
/// sent by a chip that was reset before, the chip is restarted once, and only a dip right between the
/// last check and SetTx has a reset chip told to send.
#[test]
fn a_dip_at_any_point_of_a_transmit_is_found_and_sends_nothing() {
    let _c = clock();
    for duty_cycle in [false, true] {
        for (lbt, busy) in [(true, false), (true, true), (false, false)] {
            let (set_tx, steps) = transmit_steps(duty_cycle, 2, lbt, busy);
            for at in 0..steps {
                let what = format!(
                    "duty cycle {duty_cycle}, LBT {lbt}, busy {busy}, {at} of {set_tx}/{steps}"
                );
                let (chip, service, mut port) = rig(duty_cycle, 15);
                drive(service, async {
                    live(&mut port, 2, |_| false).await;
                    chip.borrow_mut().busy = busy;
                    chip.borrow_mut().dip_in = Some(at);
                    let sent = send(&mut port, lbt, 1_000).await;
                    chip.borrow_mut().busy = false;
                    {
                        let c = chip.borrow();
                        assert!(c.dip_in.is_none(), "{what}");
                        assert_eq!(c.foreign, u32::from(at + 1 == set_tx), "{what}");
                        assert!(!sent || at >= set_tx, "{what}");
                        assert_eq!(c.transmits, u32::from(at >= set_tx), "{what}");
                        assert_eq!(c.longest_low_power, 0, "{what}");
                    }
                    live(&mut port, 60, |_| false).await;
                    assert_eq!(port.control().restarts().0, 1, "{what}");
                    assert!(chip.borrow_mut().receiving_as_set_up(), "{what}");
                    let c = chip.borrow();
                    assert_eq!(c.foreign, u32::from(at + 1 == set_tx), "{what}");
                });
            }
        }
    }
}

/// The bus sticks at any byte at any point of a transmit. From the last check before SetTx on nothing
/// more is sent; from the one before SetCad on the chip does not even listen by itself.
#[test]
fn a_bus_that_sticks_during_a_transmit_starts_no_other() {
    let _c = clock();
    for duty_cycle in [false, true] {
        let (set_tx, steps) = transmit_steps(duty_cycle, 1, true, false);
        for byte in 0..=0xFF {
            for at in 0..steps {
                let what = format!("duty cycle {duty_cycle}, {byte:#04x} from {at} of {set_tx}");
                let (chip, service, mut port) = rig(duty_cycle, 15);
                drive(service, async {
                    live(&mut port, 1, |_| false).await;
                    chip.borrow_mut().stick_in = Some((at, byte, None, false));
                    let sent = send(&mut port, true, 1_000).await;
                    let (transmits, cads) = (chip.borrow().transmits, chip.borrow().lbt_cads);
                    assert_eq!(transmits, u32::from(at + 1 >= set_tx), "{what}");
                    assert!(!sent || transmits == 1, "{what}");
                    // Stopped as soon as DIO1 says that the CAD is done.
                    assert_eq!(chip.borrow().longest_low_power, 0, "{what}");
                    // A frame held back by the receive gate leaves finding it to the samples.
                    assert!(live(&mut port, 45, restarted).await, "{what}");
                    live(&mut port, 6, |_| false).await;
                    assert_eq!(chip.borrow().transmits, transmits, "{what}");
                    assert_eq!(chip.borrow().lbt_cads, cads, "{what}");
                    assert_eq!(chip.borrow().foreign, 0, "{what}");
                });
            }
        }
    }
}

/// The chip hears nothing any more: a low-power start in progress ends with the reset of the
/// restart, at once if DIO1 still works and after the CAD's time limit if it does not.
#[test]
fn a_chip_that_goes_deaf_during_a_transmit_is_reset() {
    let _c = clock();
    for duty_cycle in [false, true] {
        let (_, steps) = transmit_steps(duty_cycle, 1, true, false);
        for byte in [0x00, 0xFF, 0x22, 0x80] {
            for (dio1, limit) in [(None, 1), (Some(false), 201)] {
                let mut longest = 0;
                for at in 0..steps {
                    let (chip, service, mut port) = rig(duty_cycle, 15);
                    drive(service, async {
                        live(&mut port, 1, |_| false).await;
                        chip.borrow_mut().stick_in = Some((at, byte, dio1, true));
                        send(&mut port, true, 1_000).await;
                        live(&mut port, 45, |_| false).await;
                        assert!(restarted(&port), "{byte:#04x} from {at}");
                        let c = chip.borrow();
                        assert!(c.low_power.is_none(), "{byte:#04x} from {at}");
                        assert!(c.transmits <= 1 && c.foreign == 0);
                        longest = longest.max(c.longest_low_power);
                    });
                }
                assert!(longest <= limit, "{byte:#04x}, {dio1:?}: {longest} ms");
            }
        }
    }
}

/// The same soon after another restart, when the next bring-up waits: the reset does not.
#[test]
fn a_chip_that_goes_deaf_again_is_reset_before_the_pause() {
    let _c = clock();
    for duty_cycle in [false, true] {
        let (_, steps) = transmit_steps(duty_cycle, 1, true, false);
        let mut waited = false;
        for at in 0..steps {
            let (chip, service, mut port) = rig(duty_cycle, 15);
            drive(service, async {
                live(&mut port, 1, |_| false).await;
                chip.borrow_mut().reset();
                assert!(live(&mut port, 45, restarted).await);
                assert!(live(&mut port, 2, RadioPort::is_in_recv_mode).await);
                live(&mut port, 1, |_| false).await;
                let restarts = port.control().restarts().0;
                assert_eq!(restarts, 1);
                chip.borrow_mut().stick_in = Some((at, 0xFF, None, true));
                start(&mut port, true);
                for _ in 0..200 {
                    MockDriver::get().advance(Duration::from_millis(1));
                    for _ in 0..4 {
                        yield_now().await;
                    }
                }
                let c = chip.borrow();
                assert!(c.low_power.is_none(), "from {at}");
                assert!(c.longest_low_power <= 1, "from {at}");
                // The chip is off the air although its bring-up is still to come.
                waited |= c.lbt_cads > 0 && port.control().restarts().0 == restarts;
            });
        }
        assert!(waited);
    }
}

/// One failed check before a settings change, or one bad status byte at any register read of it.
#[test]
fn a_glitch_around_a_settings_change_restarts_nothing() {
    let _c = clock();
    for duty_cycle in [false, true] {
        let (chip, service, mut port) = rig(duty_cycle, 15);
        // Without transmits only the samples read registers.
        port.control().set_tx_open(false);
        drive(service, async {
            for i in 0..5 {
                live(&mut port, 31, |_| false).await;
                let glitch = chip.borrow().ocp_reads;
                chip.borrow_mut().bad_status = Some(0);
                let hit = live(&mut port, 30, |_| chip.borrow().ocp_reads > glitch).await;
                assert!(hit && chip.borrow().bad_status.is_none());
                port.control().set_modem_config(modem(7 + i));
                live(&mut port, 1, |_| false).await;
                assert_eq!(port.control().restarts().0, 0);
                assert_eq!(port.control().running_config(), Some(modem(7 + i)));
            }
            for n in 0..6 {
                chip.borrow_mut().bad_status = Some(n);
                port.control().set_modem_config(modem(7 + n as u8 % 5));
                live(&mut port, 1, |_| false).await;
                assert!(chip.borrow().bad_status.is_none(), "read {n}");
                assert_eq!(port.control().restarts().0, 0, "read {n}");
            }
            assert!(chip.borrow_mut().receiving_as_set_up());
        });
    }
}

/// Warm sleep, in the duty cycle and in the AGC reset, with nothing sent that would write OCP anew.
#[test]
fn warm_sleep_is_not_taken_for_a_reset() {
    let _c = clock();
    for duty_cycle in [false, true] {
        let (chip, service, mut port) = rig(duty_cycle, 15);
        port.control().set_tx_open(false);
        drive(service, async {
            live(&mut port, 120, |_| false).await;
            let before = chip.borrow().warm_sleeps;
            assert_eq!(before > 0, duty_cycle);
            for _ in 0..5 {
                let sleeps = chip.borrow().warm_sleeps;
                port.control().reset_agc();
                live(&mut port, 1, |_| false).await;
                assert!(chip.borrow().warm_sleeps > sleeps);
                live(&mut port, 60, |_| false).await;
            }
            assert_eq!(chip.borrow().transmits, 0);
            assert_eq!(port.control().restarts().0, 0);
            assert!(chip.borrow_mut().receiving_as_set_up());
        });
    }
}

/// Four frames a second for ten minutes, the header and the end of each as events of their own.
#[test]
fn heavy_traffic_has_a_sound_chip_checked_and_costs_no_frame() {
    let _c = clock();
    for duty_cycle in [false, true] {
        let (chip, service, mut port) = rig(duty_cycle, 15);
        drive(service, async {
            live(&mut port, 20, |_| false).await;
            let (reads, recv) = (chip.borrow().ocp_reads, port.stats().recv);
            let mut buf = [0u8; MAX_TRANS_UNIT];
            let mut frames = 0;
            for i in 0..120_000u32 {
                MockDriver::get().advance(Duration::from_millis(5));
                yield_now().await;
                // The preamble is long enough for the next RX window.
                if i % 50 < 40 && frames == i / 50 && chip.borrow_mut().header() {
                    frames += 1;
                }
                if i % 50 == 45 {
                    assert_eq!(frames, i / 50 + 1, "no window for the frame");
                    assert!(chip.borrow_mut().frame(), "frame {frames} cut off");
                }
                while port.recv_raw(&mut buf).is_some() {}
                port.maintenance(Instant::now().as_millis() as u32);
                if i % 1100 == 0 {
                    let _ = port.start_send_raw(&[1, 2, 3]);
                }
                let _ = port.take_send_outcome();
            }
            live(&mut port, 1, |_| false).await;
            let checks = chip.borrow().ocp_reads - reads;
            assert_eq!(port.stats().recv - recv, frames);
            assert_eq!(port.control().restarts().0, 0);
            // Two events a frame, a check every eight; the samples add at most one every 5 s.
            assert!(checks > 500, "{checks} checks");
        });
    }
}

/// Frames, transmits, probes and settings changes on a sound chip.
#[test]
fn a_sound_chip_is_not_restarted() {
    let _c = clock();
    for duty_cycle in [false, true] {
        let (chip, service, mut port) = rig(duty_cycle, 15);
        drive(service, async {
            for i in 0..600u32 {
                live(&mut port, 6, |_| false).await;
                // Wait for an RX window if the chip sleeps.
                assert!(live(&mut port, 2, |_| chip.borrow_mut().header()).await);
                chip.borrow_mut().frame();
                if i % 50 == 49 {
                    port.control()
                        .set_modem_config(modem(7 + (i / 50 % 5) as u8));
                }
            }
            live(&mut port, 5, |_| false).await;
            assert_eq!(port.control().restarts(), (0, RadioFault::None));
            assert!(port.stats().recv > 500, "{}", port.stats().recv);
            assert!(chip.borrow().transmits > 100);
            assert!(chip.borrow_mut().receiving_as_set_up());
        });
    }
}

/// The checks ride on the floor samples, which are as far apart as the CAD probes.
#[test]
fn at_the_longest_interval_a_dead_chip_is_found_within_nine_minutes() {
    let _c = clock();
    for duty_cycle in [false, true] {
        let (chip, service, mut port) = rig(duty_cycle, 255);
        drive(service, async {
            // A transmit would find it at once.
            port.control().set_tx_open(false);
            live(&mut port, 300, |_| false).await;
            chip.borrow_mut().stuck = Some(0xFF);
            chip.borrow_mut().dio1 = Some(false);
            let start = Instant::now().as_secs();
            let took = Cell::new(0);
            assert!(live(&mut port, 540, restarted).await);
            took.set(Instant::now().as_secs() - start);
            assert!(took.get() > 60, "{} s", took.get());
        });
    }
}

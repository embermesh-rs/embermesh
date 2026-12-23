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
use meshcore::radio::Radio;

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
    /// DIO1 held at this level.
    dio1: Option<bool>,
    /// The supply dips right before this many further transactions.
    dip_in: Option<u32>,
    transactions: u32,
    /// The register read after this many more comes with a status byte no chip sends.
    bad_status: Option<u32>,
    /// SetPaConfig sets OCP to the default for the PA. RadioLib's handling suggests so, ZephCore
    /// denies it.
    pa_sets_ocp: bool,
    /// Duty cycle: when it began, and its RX and sleep times in us.
    cycle: Option<(u64, u64, u64)>,
    /// A header was received in this RX, which holds a duty-cycled chip awake for the payload.
    header: bool,
    warm_sleeps: u32,
    ocp_reads: u32,
    now: u64,
    in_ms: u32,
    transmits: u32,
}

impl Chip {
    /// What a reset, by NRESET or by a dip, leaves.
    fn reset(&mut self) {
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

    /// A sleep with warm start. The retention list holds, as ZephCore's driver relies on, and the
    /// LoRa modem's own registers (0x07xx), as RadioLib documents for `sleep(true)`. Everything
    /// else not on the list is lost here, OCP too: ZephCore says it is kept, which is not proven.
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
        self.mode == 5
            && self.regs[&REG_OCP] == 0x38
            && self.regs.contains_key(&REG_RX_GAIN)
            && [
                SET_DIO3_AS_TCXO,
                SET_DIO2_AS_RF_SWITCH,
                SET_DIO_IRQ_PARAMS,
                SET_RF_FREQUENCY,
            ]
            .iter()
            .all(|op| self.set.contains_key(op))
    }

    fn answer(&self, w: &[u8], buf: &mut [u8]) {
        // The status byte comes out behind the opcode; commands read here with a NOP after it
        // have had it already.
        let status = self.mode << 4 | 2;
        let mut out = Vec::new();
        if w.len() == 1 {
            out.push(status);
        }
        match w[0] {
            GET_IRQ_STATUS => out.extend(self.irq.to_be_bytes()),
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
            SET_PA_CONFIG if self.pa_sets_ocp => {
                self.regs.insert(REG_OCP, 0x38);
            }
            SET_CAD => self.raise(IRQ_CAD_DONE),
            SET_TX => {
                self.transmits += 1;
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
                    let status = if c.bad_status == Some(0) {
                        0xFF
                    } else {
                        c.mode << 4 | 2
                    };
                    c.bad_status = c.bad_status.and_then(|n| n.checked_sub(1));
                    b.fill(c.stuck.unwrap_or(status));
                }
                Operation::DelayNs(_) => {}
                _ => panic!("unexpected SPI operation"),
            }
        }
        if w[..3.min(w.len())] == [READ_REGISTER, 0x08, 0xE7] {
            c.ocp_reads += 1;
        }
        c.command(&w);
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
        Ok(self.0.borrow_mut().asleep())
    }
    fn is_low(&mut self) -> Result<bool, Infallible> {
        Ok(!self.0.borrow_mut().asleep())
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
            if self.0.borrow_mut().asleep() {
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

/// SetPaConfig may set OCP: the dip then has to show before that command. One right between that
/// read and the command shows only by the CAD probes, which never finish without the IRQ routing.
#[test]
fn a_dip_is_found_too_if_set_pa_config_sets_ocp() {
    let _c = clock();
    for duty_cycle in [false, true] {
        for interval in [15, 0] {
            // In duty cycle the lost retention list gives it away as well.
            let unseen = usize::from(interval == 0 && !duty_cycle);
            let mut missed = Vec::new();
            for at in 0..60 {
                let (chip, service, mut port) = rig(duty_cycle, interval);
                chip.borrow_mut().pa_sets_ocp = true;
                port.control().set_tx_open(false);
                drive(service, async {
                    live(&mut port, 32, |_| false).await;
                    chip.borrow_mut().dip_in = Some(at);
                    port.control().set_modem_config(modem(9));
                    live(&mut port, 45, |_| false).await;
                    assert!(chip.borrow().dip_in.is_none());
                    if !chip.borrow_mut().receiving_as_set_up() {
                        missed.push(at);
                    }
                });
            }
            assert_eq!(
                missed.len(),
                unseen,
                "{missed:?}, duty cycle {duty_cycle}, interval {interval}"
            );
        }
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

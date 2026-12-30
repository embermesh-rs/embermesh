//! RadioService + RadioPort against a fake chip, on a busy-loop executor
//! with the embassy-time mock clock.

extern crate std;

use std::boxed::Box;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::vec::Vec;

use core::future::{Future, poll_fn};
use core::sync::atomic::{AtomicU8, Ordering};
use core::task::Poll;

use embassy_futures::select::{Either, select};
use embassy_futures::{block_on, yield_now};
use embassy_time::{Duration, MockDriver};
use meshcore::dispatcher::{
    DispatchHandler, DispatchIo, Dispatcher, Env, ForwardLimits, LbtRefusal, RecvAction,
    try_parse_packet,
};
use meshcore::packet::Packet;
use meshcore::radio::{Radio, RadioStats, TxStartError};
use meshcore::rng::Rng;
use meshcore::time::{ClockError, MillisClock, RtcClock, TimeSource};

use super::*;
use crate::cad::CadConfig;
use crate::port::{DamagedSlot, NOISE_FLOOR_INTERVAL_MS, RadioWake};
use crate::timing::preamble_len_for_sf;
use crate::timing::{dc_window, max_payload_ms};
use crate::types::{CadProbe, CadTx, ChipCaps, ChipHealth, ChipInfo, DcWindow, LoraChipKind};

mod noise;

/// The mock clock is global: tests that run the service take this lock.
static CLOCK: Mutex<()> = Mutex::new(());

fn clock() -> MutexGuard<'static, ()> {
    let g = CLOCK.lock().unwrap_or_else(|e| e.into_inner());
    MockDriver::get().reset();
    g
}

fn advance_ms(ms: u64) {
    MockDriver::get().advance(Duration::from_millis(ms));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Standby,
    Rx,
    Tx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FakeErr {
    Bus,
    /// The configuration itself was refused.
    Refused,
    /// The chip was reset.
    Reset,
    /// Nothing answered.
    NoAnswer,
}

#[derive(Debug)]
struct State {
    mode: Mode,
    /// IRQ bits routed to DIO1.
    irq: Irq,
    /// Next N `take_irq` calls answer empty (DIO1 was high but nothing could be read).
    empty_reads: u32,
    /// Bits only visible to a status read (PREAMBLE_DETECTED).
    polled: Irq,
    dio1_broken: bool,
    /// DIO1 stuck high in every mode, as long as `empty_reads` last.
    dio1_high: bool,
    /// DIO1 stuck high while transmitting, with these IRQs to read every time.
    stuck: Irq,
    probe_ok: bool,
    /// The next N probes fail; the one after them finds a sound chip.
    probe_faults: u32,
    /// Millisecond stamp of every probe.
    probed_at: Vec<u64>,
    /// What `check` answers; a successful probe makes it `Good` unless `incurable`.
    health: ChipHealth,
    incurable: bool,
    /// Reset behind the driver's back, but its settings read right: `check` finds out only by the
    /// mode, so not in duty cycle. A successful probe cures it.
    left_rx: bool,
    configure_ok: bool,
    /// The next N configures fail like a chip fault.
    configure_faults: u32,
    /// `agc_reset` succeeds.
    agc_ok: bool,
    /// `configure` refuses this spreading factor as a bad parameter.
    refused_sf: Option<u8>,
    start_rx_ok: bool,
    /// The next RX start fails because the chip was reset.
    start_rx_reset: bool,
    start_tx_ok: bool,
    frames: VecDeque<Result<(Vec<u8>, RxMeta), FakeErr>>,
    cad: VecDeque<Result<bool, FakeErr>>,
    /// Answers of `cad_then_tx`; empty answers `Unsupported`.
    cad_tx: VecDeque<Result<CadTx, FakeErr>>,
    rssi: i16,
    configured: Option<ModemConfig>,
    calls: Vec<&'static str>,
    tx_log: Vec<Vec<u8>>,
    /// The configuration of every transmit and every RX entry.
    tx_cfgs: Vec<ModemConfig>,
    rx_cfgs: Vec<ModemConfig>,
    cad_log: Vec<CadParams>,
    /// A configuration asked for while the next CAD runs.
    request_in_cad: Option<(crate::RadioControl, ModemConfig)>,
    cleared: Irq,
    boosts: Vec<bool>,
    /// `set_rx_boosted` succeeds.
    boost_ok: bool,
    /// Chip caps: CAD base peak, driver clamps, duty-cycle wake time.
    base: u8,
    pmin: u8,
    pmax: u8,
    dc_wake_us: u32,
    /// `start_rx_duty_cycle` cycles (true) or only enters continuous RX (false).
    dc_ok: bool,
    /// The chip is in duty-cycled RX.
    dc: bool,
    dc_windows: Vec<DcWindow>,
    /// What `dc_parked` answers.
    parked: bool,
    probe: VecDeque<Result<CadProbe, FakeErr>>,
    probe_log: Vec<(CadParams, u32)>,
    /// Raised into `polled` by `start_rx_continuous` (a signal after the switch).
    polled_after_rx: Irq,
    /// Raised into `polled` once this many RSSI reads were made (a preamble).
    preamble_after: Option<usize>,
    rssi_reads: usize,
    /// `caps().image_cal_on_temp`.
    image_cal: bool,
    /// `recalibrate` succeeds.
    recal_ok: bool,
    /// It fails because the chip was reset.
    recal_reset: bool,
    /// The queued frames are CRC-failed: `read_rx` rejects them, `read_rx_any` returns them damaged.
    damaged: bool,
    read_rx_calls: u32,
    /// `read_rx` does not end while this is set.
    hold_read: bool,
    read_any_calls: u32,
    /// RSSI reads after an RX start answer as an SX126x: -127 for 2 ms, then a climb to `rssi`
    /// that ends after 8 ms.
    slow_rssi: bool,
    rx_at: Instant,
}

impl Default for State {
    fn default() -> Self {
        Self {
            mode: Mode::Off,
            irq: Irq::empty(),
            empty_reads: 0,
            polled: Irq::empty(),
            dio1_broken: false,
            dio1_high: false,
            stuck: Irq::empty(),
            probe_ok: true,
            probe_faults: 0,
            probed_at: Vec::new(),
            health: ChipHealth::Good,
            incurable: false,
            left_rx: false,
            configure_ok: true,
            configure_faults: 0,
            agc_ok: true,
            refused_sf: None,
            start_rx_ok: true,
            start_rx_reset: false,
            start_tx_ok: true,
            frames: VecDeque::new(),
            cad: VecDeque::new(),
            cad_tx: VecDeque::new(),
            rssi: -110,
            configured: None,
            calls: Vec::new(),
            tx_log: Vec::new(),
            tx_cfgs: Vec::new(),
            rx_cfgs: Vec::new(),
            cad_log: Vec::new(),
            request_in_cad: None,
            cleared: Irq::empty(),
            boosts: Vec::new(),
            boost_ok: true,
            base: 22,
            pmin: 12,
            pmax: 48,
            dc_wake_us: 1500,
            dc_ok: true,
            dc: false,
            dc_windows: Vec::new(),
            parked: false,
            probe: VecDeque::new(),
            probe_log: Vec::new(),
            polled_after_rx: Irq::empty(),
            preamble_after: None,
            rssi_reads: 0,
            image_cal: false,
            recal_ok: true,
            recal_reset: false,
            damaged: false,
            read_rx_calls: 0,
            hold_read: false,
            read_any_calls: 0,
            slow_rssi: false,
            rx_at: Instant::from_ticks(0),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Fake(Arc<Mutex<State>>);

impl Fake {
    fn st(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn raise(&self, irq: Irq) {
        self.st().irq |= irq;
    }
    fn mode(&self) -> Mode {
        self.st().mode
    }
    fn count(&self, call: &str) -> usize {
        self.st().calls.iter().filter(|c| **c == call).count()
    }
    /// Queue a good frame and raise RX_DONE.
    fn deliver(&self, data: &[u8], rssi_dbm: i16, snr_q4: i8) {
        let meta = RxMeta {
            len: u8::try_from(data.len()).unwrap(),
            snr_q4,
            rssi_dbm,
        };
        let mut st = self.st();
        st.frames.push_back(Ok((data.to_vec(), meta)));
        st.irq |= Irq::RX_DONE;
    }
}

impl LoRaChip for Fake {
    type Error = FakeErr;

    async fn probe(&mut self) -> Result<ChipInfo, FakeErr> {
        let mut st = self.st();
        st.calls.push("probe");
        st.probed_at.push(Instant::now().as_millis());
        if !st.probe_ok || st.probe_faults > 0 {
            st.probe_faults = st.probe_faults.saturating_sub(1);
            return Err(FakeErr::Bus);
        }
        st.left_rx = false;
        if !st.incurable {
            st.health = ChipHealth::Good;
        }
        st.mode = Mode::Standby;
        st.configured = None;
        Ok(ChipInfo {
            kind: LoraChipKind::Sx1262,
            version: 0x0001,
        })
    }
    async fn init(&mut self, _hw: &LoraHwCaps) -> Result<(), FakeErr> {
        self.st().calls.push("init");
        Ok(())
    }
    async fn configure(&mut self, cfg: &ModemConfig) -> Result<(), FakeErr> {
        let mut st = self.st();
        st.calls.push("configure");
        st.mode = Mode::Standby;
        if st.refused_sf == Some(cfg.sf) {
            return Err(FakeErr::Refused);
        }
        // As the drivers: from here on a failure leaves the chip unconfigured.
        st.configured = None;
        if !st.configure_ok || st.configure_faults > 0 {
            st.configure_faults = st.configure_faults.saturating_sub(1);
            return Err(FakeErr::Bus);
        }
        st.configured = Some(*cfg);
        Ok(())
    }
    fn is_config_refused(e: &FakeErr) -> bool {
        *e == FakeErr::Refused
    }
    fn error_health(e: &FakeErr) -> ChipHealth {
        match e {
            FakeErr::Reset => ChipHealth::Reset,
            FakeErr::NoAnswer => ChipHealth::NoAnswer,
            FakeErr::Bus | FakeErr::Refused => ChipHealth::Good,
        }
    }
    async fn start_rx_continuous(&mut self) -> Result<(), FakeErr> {
        let mut st = self.st();
        st.calls.push("start_rx");
        if core::mem::take(&mut st.start_rx_reset) {
            return Err(FakeErr::Reset);
        }
        if !st.start_rx_ok || st.configured.is_none() {
            return Err(FakeErr::Bus);
        }
        let on = st.configured.unwrap();
        st.rx_cfgs.push(on);
        st.irq = Irq::empty();
        st.polled = st.polled_after_rx;
        st.mode = Mode::Rx;
        st.dc = false;
        st.rx_at = Instant::now();
        Ok(())
    }
    async fn start_rx_duty_cycle(&mut self, w: &DcWindow) -> Result<bool, FakeErr> {
        if !self.st().dc_ok {
            return self.start_rx_continuous().await.map(|()| false);
        }
        let mut st = self.st();
        st.calls.push("start_dc");
        if !st.start_rx_ok || st.configured.is_none() {
            return Err(FakeErr::Bus);
        }
        st.dc_windows.push(*w);
        st.irq = Irq::empty();
        st.polled = Irq::empty();
        st.mode = Mode::Rx;
        st.dc = true;
        Ok(true)
    }
    async fn dc_parked(&mut self) -> Result<bool, FakeErr> {
        let mut st = self.st();
        st.calls.push("dc_parked");
        Ok(st.parked)
    }
    async fn cad_probe(&mut self, p: &CadParams, rx_timeout_ms: u32) -> Result<CadProbe, FakeErr> {
        let mut st = self.st();
        st.calls.push("cad_probe");
        st.probe_log.push((*p, rx_timeout_ms));
        st.dc = false;
        let r = st.probe.pop_front().unwrap_or(Ok(CadProbe::Free));
        st.mode = if matches!(r, Ok(CadProbe::Busy)) {
            st.irq = Irq::empty();
            st.rx_at = Instant::now();
            Mode::Rx
        } else {
            Mode::Standby
        };
        r
    }
    async fn wait_dio1(&mut self) -> Result<(), FakeErr> {
        poll_fn(|_| {
            let st = self.st();
            if st.dio1_broken {
                Poll::Ready(Err(FakeErr::Bus))
            } else if st.dio1_high && st.empty_reads > 0 {
                Poll::Ready(Ok(()))
            } else if st.irq.is_empty() && (st.stuck.is_empty() || st.mode != Mode::Tx) {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        })
        .await
    }
    async fn take_irq(&mut self) -> Result<Irq, FakeErr> {
        let mut st = self.st();
        let mut irq = st.irq | st.polled;
        if st.mode == Mode::Tx {
            irq |= st.stuck;
        }
        st.irq = Irq::empty();
        if st.empty_reads > 0 {
            // A chip whose answer the driver could not trust: DIO1 was high, the read is empty.
            st.empty_reads -= 1;
            st.polled = Irq::empty();
            return Ok(Irq::empty());
        }
        st.polled = Irq::empty();
        if st.mode == Mode::Tx && irq.intersects(Irq::TX_DONE | Irq::TIMEOUT) {
            st.mode = Mode::Standby;
        }
        Ok(irq)
    }
    async fn irq_status(&mut self) -> Result<Irq, FakeErr> {
        let st = self.st();
        // BUSY is high while the duty-cycled chip sleeps: the driver answers
        // empty without SPI.
        if st.dc {
            return Ok(Irq::empty());
        }
        Ok(st.irq | st.polled)
    }
    async fn clear_irq(&mut self, irq: Irq) -> Result<(), FakeErr> {
        let mut st = self.st();
        st.irq.remove(irq);
        st.polled.remove(irq);
        st.cleared |= irq;
        Ok(())
    }
    async fn read_rx(&mut self, buf: &mut [u8; 255]) -> Result<RxMeta, FakeErr> {
        while self.st().hold_read {
            yield_now().await;
        }
        let mut st = self.st();
        st.read_rx_calls += 1;
        let (data, meta) = st.frames.pop_front().ok_or(FakeErr::Bus)??;
        if st.damaged {
            return Err(FakeErr::Bus);
        }
        buf[..data.len()].copy_from_slice(&data);
        Ok(meta)
    }
    async fn read_rx_any(&mut self, buf: &mut [u8; 255]) -> Result<RxRead, FakeErr> {
        let mut st = self.st();
        st.read_any_calls += 1;
        let (data, meta) = st.frames.pop_front().ok_or(FakeErr::Bus)??;
        buf[..data.len()].copy_from_slice(&data);
        Ok(if st.damaged {
            RxRead::Damaged(meta)
        } else {
            RxRead::Clean(meta)
        })
    }
    async fn cad(&mut self, p: &CadParams) -> Result<bool, FakeErr> {
        let mut st = self.st();
        st.calls.push("cad");
        st.cad_log.push(*p);
        if let Some((ctl, cfg)) = st.request_in_cad.take() {
            ctl.set_modem_config(cfg);
        }
        st.mode = Mode::Standby;
        st.cad.pop_front().unwrap_or(Ok(false))
    }
    async fn cad_then_tx(&mut self, p: &CadParams, data: &[u8]) -> Result<CadTx, FakeErr> {
        let mut st = self.st();
        st.calls.push("cad_then_tx");
        let r = st.cad_tx.pop_front().unwrap_or(Ok(CadTx::Unsupported));
        if !matches!(r, Ok(CadTx::Unsupported)) {
            if let Some((ctl, cfg)) = st.request_in_cad.take() {
                ctl.set_modem_config(cfg);
            }
            st.cad_log.push(*p);
        }
        match r {
            Ok(CadTx::Started) => {
                st.tx_log.push(data.to_vec());
                let on = st.configured.unwrap();
                st.tx_cfgs.push(on);
                st.irq = Irq::empty();
                st.mode = Mode::Tx;
            }
            _ => st.mode = Mode::Standby,
        }
        r
    }
    async fn start_tx(&mut self, data: &[u8]) -> Result<(), FakeErr> {
        let mut st = self.st();
        st.calls.push("start_tx");
        if !st.start_tx_ok {
            return Err(FakeErr::Bus);
        }
        let on = st.configured.unwrap();
        st.tx_cfgs.push(on);
        st.tx_log.push(data.to_vec());
        st.irq = Irq::empty();
        st.mode = Mode::Tx;
        Ok(())
    }
    async fn standby(&mut self) -> Result<(), FakeErr> {
        let mut st = self.st();
        st.calls.push("standby");
        st.mode = Mode::Standby;
        Ok(())
    }
    async fn rssi_inst(&mut self) -> Result<i16, FakeErr> {
        let mut st = self.st();
        st.calls.push("rssi");
        st.rssi_reads += 1;
        // The bus of a chip that is not itself reads zeros.
        if st.health != ChipHealth::Good {
            return Ok(0);
        }
        let rx_us = (Instant::now() - st.rx_at).as_micros();
        if st.slow_rssi && rx_us < 8_000 {
            let climbed = rx_us.saturating_sub(2_000) as i16 / 100 * (st.rssi + 127) / 60;
            return Ok(-127 + climbed);
        }
        if st.preamble_after == Some(st.rssi_reads) {
            st.polled |= Irq::PREAMBLE_DETECTED;
        }
        Ok(st.rssi)
    }
    async fn agc_reset(&mut self) -> Result<(), FakeErr> {
        let mut st = self.st();
        st.calls.push("agc_reset");
        st.mode = Mode::Standby;
        if st.agc_ok { Ok(()) } else { Err(FakeErr::Bus) }
    }
    async fn set_rx_boosted(&mut self, on: bool) -> Result<(), FakeErr> {
        let mut st = self.st();
        st.calls.push("set_rx_boosted");
        st.boosts.push(on);
        if st.boost_ok {
            Ok(())
        } else {
            Err(FakeErr::Bus)
        }
    }
    async fn recalibrate(&mut self) -> Result<(), FakeErr> {
        let mut st = self.st();
        st.calls.push("recalibrate");
        st.mode = Mode::Standby;
        if core::mem::take(&mut st.recal_reset) {
            Err(FakeErr::Reset)
        } else if st.recal_ok {
            Ok(())
        } else {
            Err(FakeErr::Bus)
        }
    }
    async fn check(&mut self) -> Result<ChipHealth, FakeErr> {
        let mut st = self.st();
        st.calls.push("check");
        if st.left_rx && !st.dc {
            return Ok(ChipHealth::Reset);
        }
        Ok(st.health)
    }
    async fn sleep(&mut self) -> Result<(), FakeErr> {
        let mut st = self.st();
        st.calls.push("sleep");
        st.mode = Mode::Off;
        Ok(())
    }
    /// One lower from 8 symbols, as the real chips correct it.
    fn cad_base_peak(&self, symbols: u8) -> u8 {
        self.st().base.saturating_sub(u8::from(symbols >= 8))
    }
    fn caps(&self) -> ChipCaps {
        let st = self.st();
        ChipCaps {
            needs_agc_reset: true,
            image_cal_on_temp: st.image_cal,
            cad_base_peak: st.base,
            cad_peak_min: st.pmin,
            cad_peak_max: st.pmax,
            dc_wake_us: st.dc_wake_us,
        }
    }
}

#[derive(Default)]
struct TestWake(AtomicU8);

impl RadioWake for TestWake {
    fn wake(&self, ev: RadioEvent) {
        self.0.fetch_or(ev.bits(), Ordering::AcqRel);
    }
}

impl TestWake {
    fn take(&self) -> RadioEvent {
        RadioEvent::from_bits_truncate(self.0.swap(0, Ordering::AcqRel))
    }
}

const HW: LoraHwCaps = LoraHwCaps {
    chip: LoraChipKind::Sx1262,
    tcxo: None,
    dio2_rf_switch: true,
    rx_tx_enable_pins: false,
    max_power_dbm: 22,
    regulator_dcdc: true,
    pa_mode: crate::types::PaMode::Table,
};

fn modem(sf: u8) -> ModemConfig {
    ModemConfig {
        freq_hz: 869_618_000,
        bw_hz: 62_500,
        sf,
        cr: 5,
        tx_power_dbm: 22,
        sync_word: 0x12,
        preamble_len: preamble_len_for_sf(sf),
    }
}

struct Rig {
    shared: &'static RadioShared,
    fake: Fake,
    wake: &'static TestWake,
    service: RadioService<Fake>,
    port: RadioPort,
}

fn rig_with(f: impl FnOnce(&mut State)) -> Rig {
    let fake = Fake::default();
    f(&mut fake.st());
    let wake: &'static TestWake = Box::leak(Box::default());
    let shared: &'static RadioShared =
        Box::leak(Box::new(RadioShared::new(wake, Box::leak(Box::default()))));
    let (service, port) = radio_split(fake.clone(), HW, modem(8), shared);
    // The tests transmit; the gate itself is tested in port.rs.
    port.control().set_tx_open(true);
    // The role's settings, asked for before the service starts.
    port.control().set_modem_config(modem(8));
    Rig {
        shared,
        fake,
        wake,
        service,
        port,
    }
}

fn rig() -> Rig {
    rig_with(|_| {})
}

/// Run the service alongside `script` until the script ends.
fn drive<F: Future>(service: RadioService<Fake>, script: F) -> F::Output {
    block_on(async move {
        match select(service.run(), script).await {
            Either::First(never) => match never {},
            Either::Second(out) => out,
        }
    })
}

/// Yield to the service until `cond` holds.
async fn until(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..10_000 {
        if cond() {
            return;
        }
        yield_now().await;
    }
    panic!("timed out waiting for {what}");
}

/// Let the service run a while with nothing to do.
async fn settle() {
    for _ in 0..50 {
        yield_now().await;
    }
}

/// As `until`, advancing the clock 1 ms per pass (RSSI burst spacing).
async fn until_advancing(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..10_000 {
        if cond() {
            return;
        }
        advance_ms(1);
        yield_now().await;
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn run_future_is_send() {
    fn assert_send<T: Send>(_: &T) {}
    let r = rig();
    let fut = r.service.run();
    assert_send(&fut);
}

#[test]
fn bring_up_enters_rx() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    assert!(!port.is_radio_ready());
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        assert!(port.is_in_recv_mode());
    });
    assert_eq!(fake.mode(), Mode::Rx);
    assert_eq!(fake.st().configured, Some(modem(8)));
    assert_eq!(
        fake.st().calls[..4],
        ["probe", "init", "configure", "start_rx"]
    );
    assert_eq!(port.control().modem_config(), Some(modem(8)));
}

#[test]
fn configure_failure_then_reconfigure_brings_it_up() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig_with(|s| s.configure_ok = false);
    drive(service, async {
        settle().await;
        assert!(!port.is_radio_ready());
        assert!(!port.is_in_recv_mode());
        fake.st().configure_ok = true;
        port.control().set_modem_config(modem(9));
        until("ready", || port.is_radio_ready()).await;
        assert!(port.is_in_recv_mode());
    });
    assert_eq!(fake.st().configured, Some(modem(9)));
}

#[test]
fn tx_success() {
    let _c = clock();
    let Rig {
        fake,
        wake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        assert_eq!(port.start_send_raw(&[1, 2, 3]), Ok(()));
        assert!(port.is_tx_active());
        assert_eq!(port.start_send_raw(&[4]), Err(TxStartError::Busy));
        until("tx", || fake.mode() == Mode::Tx).await;
        // TX_START is raised once the chip is on air, before TX_DONE.
        assert_eq!(wake.take(), RadioEvent::TX_START);
        assert!(!port.is_in_recv_mode());
        assert_eq!(port.take_send_outcome(), None);
        advance_ms(150);
        fake.raise(Irq::TX_DONE);
        until("tx end", || !port.is_tx_active()).await;
        // Published before tx_active dropped.
        assert_eq!(
            port.take_send_outcome(),
            Some(TxOutcome::Sent { airtime_ms: 150 })
        );
        assert_eq!(port.take_send_outcome(), None);
        assert!(port.is_in_recv_mode());
        port.on_send_finished();
    });
    assert_eq!(fake.mode(), Mode::Rx);
    assert_eq!(fake.st().tx_log, [std::vec![1, 2, 3]]);
    assert_eq!(fake.count("cad"), 1);
    assert_eq!(wake.take(), RadioEvent::TX_DONE);
    assert_eq!(port.stats().sent, 1);
    let cad = port.control().cad_status();
    assert_eq!((cad.runs, cad.busy, cad.errors), (1, 0, 0));
    assert_eq!(
        cad.last_params,
        Some(CadParams {
            det_peak: 22,
            det_min: CAD_DET_MIN,
            symbols: 4
        })
    );
}

#[test]
fn tx_too_long_is_refused_synchronously() {
    let _c = clock();
    let Rig {
        service, mut port, ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        assert_eq!(
            port.start_send_raw(&[0; MAX_TRANS_UNIT + 1]),
            Err(TxStartError::TooLong)
        );
        assert!(!port.is_tx_active());
        assert_eq!(port.start_send_raw(&[0; MAX_TRANS_UNIT]), Ok(()));
    });
}

#[test]
fn empty_frame_fails_without_touching_the_chip() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.start_send_raw(&[]).unwrap();
        until("tx end", || !port.is_tx_active()).await;
        assert_eq!(port.take_send_outcome(), Some(TxOutcome::Failed));
    });
    assert_eq!(fake.count("cad"), 0);
    assert_eq!(fake.mode(), Mode::Rx);
}

fn lbt_refused(setup: impl FnOnce(&mut State)) -> (Fake, RadioPort) {
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(setup);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.start_send_raw(&[9; 20]).unwrap();
        until("tx end", || !port.is_tx_active()).await;
        assert_eq!(port.take_send_outcome(), Some(TxOutcome::LbtRefused));
        assert!(port.is_in_recv_mode());
    });
    assert!(fake.st().tx_log.is_empty());
    assert_eq!(fake.mode(), Mode::Rx);
    assert_eq!(port.stats().sent, 0);
    (fake, port)
}

#[test]
fn lbt_cad_busy_refuses() {
    let _c = clock();
    let (_, port) = lbt_refused(|s| s.cad.push_back(Ok(true)));
    let cad = port.control().cad_status();
    assert_eq!((cad.runs, cad.busy, cad.errors), (1, 1, 0));
}

#[test]
fn lbt_cad_error_refuses() {
    let _c = clock();
    let (_, port) = lbt_refused(|s| s.cad.push_back(Err(FakeErr::Bus)));
    let cad = port.control().cad_status();
    assert_eq!((cad.runs, cad.busy, cad.errors), (1, 0, 1));
}

#[test]
fn chip_cad_then_tx_started_sends() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.cad_tx.push_back(Ok(CadTx::Started)));
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.start_send_raw(&[1, 2, 3]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        fake.raise(Irq::TX_DONE);
        until("tx end", || !port.is_tx_active()).await;
        assert!(matches!(
            port.take_send_outcome(),
            Some(TxOutcome::Sent { .. })
        ));
    });
    assert_eq!(fake.st().tx_log, [std::vec![1, 2, 3]]);
    assert_eq!(fake.count("cad_then_tx"), 1);
    assert_eq!(fake.count("cad"), 0);
    assert_eq!(fake.count("start_tx"), 0);
    assert_eq!(port.stats().sent, 1);
    let cad = port.control().cad_status();
    assert_eq!((cad.runs, cad.busy, cad.errors), (1, 0, 0));
}

#[test]
fn chip_cad_then_tx_started_chip_timeout_fails() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.cad_tx.push_back(Ok(CadTx::Started)));
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.start_send_raw(&[1, 2, 3]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        fake.raise(Irq::TIMEOUT);
        until("tx end", || !port.is_tx_active()).await;
        assert_eq!(port.take_send_outcome(), Some(TxOutcome::Failed));
    });
    assert_eq!(port.stats().sent, 0);
}

#[test]
fn chip_cad_then_tx_busy_refuses() {
    let _c = clock();
    let (fake, port) = lbt_refused(|s| s.cad_tx.push_back(Ok(CadTx::Busy)));
    assert_eq!(fake.count("cad_then_tx"), 1);
    assert_eq!(fake.count("cad"), 0);
    assert_eq!(fake.count("start_tx"), 0);
    let cad = port.control().cad_status();
    assert_eq!((cad.runs, cad.busy, cad.errors), (1, 1, 0));
}

#[test]
fn chip_cad_then_tx_error_refuses() {
    let _c = clock();
    let (fake, port) = lbt_refused(|s| s.cad_tx.push_back(Err(FakeErr::Bus)));
    assert_eq!(fake.count("cad"), 0);
    // The chip may have been left transmitting or with its oscillator held.
    let calls = fake.st().calls.clone();
    let at = calls.iter().position(|c| *c == "cad_then_tx").unwrap();
    assert_eq!(calls[at + 1], "standby");
    let cad = port.control().cad_status();
    assert_eq!((cad.runs, cad.busy, cad.errors), (1, 0, 1));
}

#[test]
fn chip_cad_then_tx_unsupported_uses_the_host_path() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.cad_tx.push_back(Ok(CadTx::Unsupported)));
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.start_send_raw(&[1, 2, 3]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        fake.raise(Irq::TX_DONE);
        until("tx end", || !port.is_tx_active()).await;
        assert!(matches!(
            port.take_send_outcome(),
            Some(TxOutcome::Sent { .. })
        ));
    });
    assert_eq!(fake.count("cad_then_tx"), 1);
    assert_eq!(fake.count("cad"), 1);
    assert_eq!(fake.count("start_tx"), 1);
    assert_eq!(port.stats().sent, 1);
    let cad = port.control().cad_status();
    assert_eq!((cad.runs, cad.busy, cad.errors), (1, 0, 0));
}

#[test]
fn start_tx_error_refuses() {
    let _c = clock();
    let (fake, _) = lbt_refused(|s| s.start_tx_ok = false);
    assert_eq!(fake.count("start_tx"), 1);
}

#[test]
fn cad_override_is_used() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    let p = CadParams {
        det_peak: 30,
        det_min: 12,
        symbols: 8,
    };
    port.control().set_cad_params(Some(p));
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.start_send_raw(&[1]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        fake.raise(Irq::TX_DONE);
        until("tx end", || !port.is_tx_active()).await;
    });
    assert_eq!(fake.st().cad_log, [p]);
}

#[test]
fn header_valid_gate_refuses_tx_before_cad() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.raise(Irq::HEADER_VALID);
        until("latched", || port.is_receiving()).await;
        // The dispatcher skipped its check: the service still refuses.
        port.start_send_raw(&[1; 10]).unwrap();
        until("tx end", || !port.is_tx_active()).await;
        assert_eq!(port.take_send_outcome(), Some(TxOutcome::Gated));
        // The frame completes: drained, gate released.
        fake.deliver(&[7; 12], -80, 20);
        until("rx", || !port.is_receiving()).await;
        let mut buf = [0u8; MAX_TRANS_UNIT];
        assert_eq!(port.recv_raw(&mut buf).map(|m| m.len), Some(12));
    });
    assert_eq!(fake.count("cad"), 0);
    assert_eq!(fake.count("cad_then_tx"), 0);
    assert_eq!(fake.mode(), Mode::Rx);
}

#[test]
fn header_latch_expires_after_payload_bound() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.raise(Irq::HEADER_VALID);
        until("latched", || port.is_receiving()).await;
        // SF8/BW62.5 payload bound: 3663 ms; no terminal IRQ ever comes.
        advance_ms(3663);
        until("released", || !port.is_receiving()).await;
    });
    assert!(fake.st().cleared.contains(Irq::RX_PROGRESS));
}

#[test]
fn preamble_grace_then_release() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        // PREAMBLE_DETECTED is not on DIO1: seen only by a status read.
        fake.st().polled = Irq::PREAMBLE_DETECTED;
        until("busy", || port.is_receiving()).await;
        // Inside the 164 ms SF8 grace, still busy.
        advance_ms(100);
        port.is_receiving();
        settle().await;
        assert!(port.is_receiving());
        advance_ms(64);
        until("released", || !port.is_receiving()).await;
    });
    assert!(fake.st().cleared.contains(Irq::PREAMBLE_DETECTED));
    assert!(fake.st().polled.is_empty());
}

#[test]
fn pending_rx_done_blocks_tx_and_frame_survives() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        // A frame has finished on the chip but DIO1 has not been serviced
        // yet (status only): the CAD would destroy it, so TX is refused.
        {
            let mut st = fake.st();
            st.frames.push_back(Ok((
                std::vec![5; 8],
                RxMeta {
                    len: 8,
                    snr_q4: -4,
                    rssi_dbm: -90,
                },
            )));
            st.polled |= Irq::RX_DONE;
        }
        port.start_send_raw(&[1]).unwrap();
        until("tx end", || !port.is_tx_active()).await;
        assert_eq!(port.take_send_outcome(), Some(TxOutcome::Gated));
        // DIO1 then reaches the service and the frame is read.
        fake.raise(Irq::RX_DONE);
        until("rx", || port.stats().recv == 1).await;
        let mut buf = [0u8; MAX_TRANS_UNIT];
        assert_eq!(port.recv_raw(&mut buf).map(|m| m.len), Some(8));
    });
    assert_eq!(fake.count("cad"), 0);
}

#[test]
fn dio1_serviced_before_a_concurrent_request() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        // Both arrive before the service runs again: DIO1 is taken first,
        // then the transmit proceeds.
        fake.deliver(&[5; 8], -90, -4);
        port.start_send_raw(&[1]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        fake.raise(Irq::TX_DONE);
        until("tx end", || !port.is_tx_active()).await;
        let mut buf = [0u8; MAX_TRANS_UNIT];
        assert_eq!(port.recv_raw(&mut buf).map(|m| m.len), Some(8));
    });
}

#[test]
fn interference_threshold_marks_channel_busy() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.rssi = -60);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        // Unseeded floor (0): -60 > 0 + 14 is false.
        port.trigger_noise_floor_calibrate(14);
        port.is_receiving();
        settle().await;
        assert!(!port.is_receiving());
        // Seed the floor at -110: now -60 > -96.
        fake.st().rssi = -110;
        advance_ms(1);
        port.maintenance(0);
        until_advancing("floor", || port.noise_floor() == -110).await;
        fake.st().rssi = -60;
        port.is_receiving();
        until("busy", || port.is_receiving()).await;
        port.trigger_noise_floor_calibrate(0);
        until("free", || !port.is_receiving()).await;
    });
}

#[test]
fn rssi_inst_is_published_with_its_age() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.rssi = -107);
    let ctl = port.control();
    assert_eq!(ctl.last_rssi_inst(), None);
    assert_eq!(ctl.last_rssi_inst_age(), None);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.trigger_noise_floor_calibrate(14);
        port.is_receiving();
        settle().await;
        advance_ms(1);
        port.maintenance(0);
        until_advancing("sample", || ctl.last_rssi_inst().is_some()).await;
        assert_eq!(ctl.last_rssi_inst(), Some(-107));
        let age = ctl.last_rssi_inst_age().expect("sampled");
        advance_ms(3000);
        let older = ctl.last_rssi_inst_age().expect("sampled");
        assert_eq!((older - age).as_millis(), 3000);
        // A later sample replaces it.
        fake.st().rssi = -100;
        port.maintenance(NOISE_FLOOR_INTERVAL_MS * 2);
        until_advancing("resample", || ctl.last_rssi_inst() == Some(-100)).await;
        assert!(ctl.last_rssi_inst_age().unwrap() < older);
    });
}

#[test]
fn rx_drain_order_meta_and_stats() {
    let _c = clock();
    let Rig {
        fake,
        wake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.deliver(&[1; 10], -70, 22);
        until("rx 1", || port.stats().recv == 1).await;
        fake.deliver(&[2; 255], -100, -30);
        until("rx 2", || port.stats().recv == 2).await;
    });
    assert_eq!(wake.take(), RadioEvent::RX);
    let mut buf = [0u8; MAX_TRANS_UNIT];
    let m = port.recv_raw(&mut buf).unwrap();
    assert_eq!(
        m,
        RxMeta {
            len: 10,
            snr_q4: 22,
            rssi_dbm: -70
        }
    );
    assert_eq!(buf[..10], [1; 10]);
    assert_eq!((port.last_rssi(), port.last_snr()), (-70.0, 5.5));
    let m = port.recv_raw(&mut buf).unwrap();
    assert_eq!(m.len, 255);
    assert_eq!(buf, [2; 255]);
    assert_eq!((port.last_rssi(), port.last_snr()), (-100.0, -7.5));
    assert_eq!(port.recv_raw(&mut buf), None);
    assert_eq!(
        port.stats(),
        RadioStats {
            recv: 2,
            sent: 0,
            recv_errors: 0
        }
    );
}

#[test]
fn rx_queue_overflow_drops_newest() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        for i in 0..=crate::port::RX_QUEUE_LEN {
            fake.deliver(&[u8::try_from(i).unwrap(); 4], -80, 0);
            until("rx", || fake.st().irq.is_empty()).await;
        }
    });
    assert_eq!(port.stats().recv, 8);
    assert_eq!(port.stats().recv_errors, 1);
    let mut buf = [0u8; MAX_TRANS_UNIT];
    for i in 0..8u8 {
        port.recv_raw(&mut buf).unwrap();
        assert_eq!(buf[0], i);
    }
    assert_eq!(port.recv_raw(&mut buf), None);
}

#[test]
fn rx_bad_frame_counts_error() {
    let _c = clock();
    let Rig {
        fake,
        wake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        {
            let mut st = fake.st();
            st.frames.push_back(Err(FakeErr::Bus));
            st.irq |= Irq::RX_DONE | Irq::CRC_ERR;
        }
        until("error", || port.stats().recv_errors == 1).await;
    });
    let mut buf = [0u8; MAX_TRANS_UNIT];
    assert_eq!(port.recv_raw(&mut buf), None);
    assert_eq!(port.stats().recv, 0);
    // An error wakes the mesh too: a deferred transmit waits for any reception to end.
    assert_eq!(wake.take(), RadioEvent::RX);
    assert_eq!(fake.mode(), Mode::Rx);
}

/// A rig whose chip reports CRC-failed frames, with a slot attached.
fn damaged_rig() -> (Rig, &'static DamagedSlot) {
    let rig = rig_with(|st| st.damaged = true);
    let slot: &'static DamagedSlot = Box::leak(Box::default());
    rig.port.control().attach_damaged(slot);
    (rig, slot)
}

/// `(read_rx, read_rx_any)` call counts.
fn read_counts(fake: &Fake) -> (u32, u32) {
    let st = fake.st();
    (st.read_rx_calls, st.read_any_calls)
}

fn deliver_crc_failed(fake: &Fake, data: &[u8]) {
    fake.deliver(data, -90, 12);
    fake.raise(Irq::CRC_ERR | Irq::HEADER_VALID);
}

#[test]
fn damaged_capture_off_uses_read_rx_only() {
    let _c = clock();
    let (
        Rig {
            fake,
            wake,
            service,
            mut port,
            ..
        },
        slot,
    ) = damaged_rig();
    let ctl = port.control();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        // Slot attached but capture off: as without a slot.
        deliver_crc_failed(&fake, &[7; 20]);
        until("error", || port.stats().recv_errors == 1).await;
        fake.st().damaged = false;
        fake.deliver(&[1; 10], -70, 5);
        until("rx", || port.stats().recv == 1).await;
    });
    assert_eq!(read_counts(&fake), (2, 0));
    assert_eq!(ctl.damaged_stats(), (0, 0));
    let mut buf = [0u8; MAX_TRANS_UNIT];
    assert_eq!(ctl.take_damaged(&mut buf), None);
    assert_eq!(wake.take(), RadioEvent::RX);
    assert!(port.recv_raw(&mut buf).is_some());
    assert_eq!(port.recv_raw(&mut buf), None);
    let _ = slot;
}

#[test]
fn damaged_capture_without_slot_is_refused_and_uses_read_rx() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig_with(|st| st.damaged = true);
    let ctl = port.control();
    assert!(!ctl.set_damaged_capture(true));
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        deliver_crc_failed(&fake, &[7; 20]);
        until("error", || port.stats().recv_errors == 1).await;
    });
    assert_eq!(read_counts(&fake), (1, 0));
}

#[test]
fn damaged_frame_goes_to_the_slot_not_the_queue() {
    let _c = clock();
    let (
        Rig {
            fake,
            wake,
            service,
            mut port,
            ..
        },
        _slot,
    ) = damaged_rig();
    let ctl = port.control();
    assert!(ctl.set_damaged_capture(true));
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        deliver_crc_failed(&fake, &[9; 33]);
        until("captured", || ctl.damaged_stats().0 == 1).await;
    });
    assert_eq!(fake.st().read_any_calls, 1);
    assert_eq!(ctl.damaged_stats(), (1, 0));
    assert_eq!(port.stats().recv, 0);
    assert_eq!(port.stats().recv_errors, 1);
    assert_eq!(wake.take(), RadioEvent::RX);
    let mut buf = [0u8; MAX_TRANS_UNIT];
    assert_eq!(port.recv_raw(&mut buf), None);
    let meta = ctl.take_damaged(&mut buf).unwrap();
    assert_eq!((meta.len, meta.snr_q4, meta.rssi_dbm), (33, 12, -90));
    assert_eq!(&buf[..33], &[9; 33]);
    assert_eq!(ctl.take_damaged(&mut buf), None);
}

#[test]
fn damaged_frame_with_full_slot_is_dropped_and_counted() {
    let _c = clock();
    let (
        Rig {
            fake,
            wake,
            service,
            mut port,
            ..
        },
        _slot,
    ) = damaged_rig();
    let ctl = port.control();
    assert!(ctl.set_damaged_capture(true));
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        deliver_crc_failed(&fake, &[1; 8]);
        until("first", || port.stats().recv_errors == 1).await;
        let _ = wake.take();
        deliver_crc_failed(&fake, &[2; 8]);
        until("second", || port.stats().recv_errors == 2).await;
    });
    assert_eq!(ctl.damaged_stats(), (1, 1));
    assert_eq!(port.stats().recv, 0);
    // The dropped frame still woke the mesh task: a reception ended.
    assert_eq!(wake.take(), RadioEvent::RX);
    let mut buf = [0u8; MAX_TRANS_UNIT];
    assert_eq!(port.recv_raw(&mut buf), None);
    let meta = ctl.take_damaged(&mut buf).unwrap();
    assert_eq!(meta.len, 8);
    assert_eq!(buf[0], 1, "the first frame stays in the slot");
    // The slot is free again.
    assert_eq!(ctl.take_damaged(&mut buf), None);
}

#[test]
fn clean_frames_with_capture_on_take_the_normal_queue() {
    let _c = clock();
    let (
        Rig {
            fake,
            service,
            mut port,
            ..
        },
        _slot,
    ) = damaged_rig();
    let ctl = port.control();
    assert!(ctl.set_damaged_capture(true));
    // With the bench feature on, a share of clean frames would be diverted: none here.
    let _ = ctl.dmg_test(Some(0));
    fake.st().damaged = false;
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.deliver(&[5; 12], -60, 3);
        until("rx", || port.stats().recv == 1).await;
    });
    assert_eq!(ctl.damaged_stats(), (0, 0));
    assert_eq!(port.stats().recv_errors, 0);
    let mut buf = [0u8; MAX_TRANS_UNIT];
    assert_eq!(port.recv_raw(&mut buf).unwrap().len, 12);
}

#[test]
fn capture_can_be_switched_off_again() {
    let _c = clock();
    let (rig, _slot) = damaged_rig();
    let ctl = rig.port.control();
    assert!(ctl.set_damaged_capture(true));
    assert!(ctl.set_damaged_capture(false));
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig;
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        deliver_crc_failed(&fake, &[3; 9]);
        until("error", || port.stats().recv_errors == 1).await;
    });
    assert_eq!(read_counts(&fake), (1, 0));
    assert_eq!(ctl.damaged_stats(), (0, 0));
}

#[test]
fn rx_timeout_irq_rearms() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.raise(Irq::TIMEOUT);
        until("re-armed", || fake.count("start_rx") == 2).await;
    });
    assert!(port.is_in_recv_mode());
}

#[test]
fn tx_wait_times_out() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    let budget = tx_wait_budget_ms(&modem(8), 3);
    assert_eq!(budget, TX_WAIT_MIN_MS);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.start_send_raw(&[1, 2, 3]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        advance_ms(u64::from(budget) - 1);
        settle().await;
        assert!(port.is_tx_active());
        advance_ms(1);
        until("tx end", || !port.is_tx_active()).await;
        assert_eq!(port.take_send_outcome(), Some(TxOutcome::Failed));
    });
    assert_eq!(fake.count("standby"), 1);
    assert_eq!(fake.mode(), Mode::Rx);
    assert_eq!(port.stats().sent, 0);
}

#[test]
fn tx_chip_timeout_fails() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.start_send_raw(&[1]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        fake.raise(Irq::TIMEOUT);
        until("tx end", || !port.is_tx_active()).await;
        assert_eq!(port.take_send_outcome(), Some(TxOutcome::Failed));
    });
    assert_eq!(fake.mode(), Mode::Rx);
}

#[test]
fn tx_ignores_unrelated_irq() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.start_send_raw(&[1]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        fake.raise(Irq::PREAMBLE_DETECTED);
        until("taken", || fake.st().irq.is_empty()).await;
        assert!(port.is_tx_active());
        fake.raise(Irq::TX_DONE);
        until("tx end", || !port.is_tx_active()).await;
        assert!(matches!(
            port.take_send_outcome(),
            Some(TxOutcome::Sent { .. })
        ));
    });
}

#[test]
fn tx_wait_budget() {
    // Short frames: the 5 s floor. Long, slow: 2 x airtime + 1 s.
    assert_eq!(tx_wait_budget_ms(&modem(8), 10), 5000);
    let slow = ModemConfig {
        sf: 12,
        preamble_len: 16,
        ..modem(12)
    };
    let air = time_on_air_ms(&slow, 255);
    assert_eq!(tx_wait_budget_ms(&slow, 255), 2 * air + 1000);
    let zero = ModemConfig { bw_hz: 0, ..slow };
    assert_eq!(tx_wait_budget_ms(&zero, 255), TX_WAIT_MIN_MS);
}

#[test]
fn recover_rx_state_reconfigures_and_rearms() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        // DIO1 goes bad: the service leaves RX rather than spin.
        fake.st().dio1_broken = true;
        until("rx lost", || !port.is_in_recv_mode()).await;
        fake.st().dio1_broken = false;
        port.recover_rx_state();
        assert!(!port.is_receiving());
        until("rx back", || port.is_in_recv_mode()).await;
        // And it receives again.
        fake.deliver(&[3; 3], -80, 0);
        until("rx", || port.stats().recv == 1).await;
    });
    assert_eq!(fake.count("configure"), 2);
    assert_eq!(fake.count("start_rx"), 2);
}

#[test]
fn recover_clears_a_held_gate_for_the_forced_send() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.raise(Irq::HEADER_VALID);
        until("latched", || port.is_receiving()).await;
        // Dispatcher CAD-timeout path: recover, then send at once.
        port.recover_rx_state();
        assert!(!port.is_receiving());
        port.start_send_raw(&[1]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        fake.raise(Irq::TX_DONE);
        until("tx end", || !port.is_tx_active()).await;
        assert!(matches!(
            port.take_send_outcome(),
            Some(TxOutcome::Sent { .. })
        ));
    });
}

#[test]
fn a_frame_accepted_before_a_failed_recovery_goes_back() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.st().configure_ok = false;
        // Dispatcher stuck-radio path: recover, then send in the same poll. The port still reads
        // as ready, so it takes the frame.
        port.recover_rx_state();
        assert_eq!(port.start_send_raw(&[1, 2]), Ok(()));
        until("tx end", || !port.is_tx_active()).await;
        assert_eq!(port.take_send_outcome(), Some(TxOutcome::Gated));
        assert!(!port.is_radio_ready());
        assert_eq!(port.control().lbt_counters().gate, 1);

        // The next try succeeds and the frame goes out.
        fake.st().configure_ok = true;
        until_advancing("ready again", || port.is_radio_ready()).await;
        let out = send_and_finish(&fake, &mut port, true).await;
        assert!(matches!(out, Some(TxOutcome::Sent { .. })));

        // An empty frame can never be sent: it fails, whatever the radio's state.
        for ok in [true, false] {
            fake.st().configure_ok = ok;
            port.recover_rx_state();
            assert_eq!(port.start_send_raw(&[]), Ok(()));
            until("tx end", || !port.is_tx_active()).await;
            assert_eq!(port.take_send_outcome(), Some(TxOutcome::Failed));
        }
    });
    assert_eq!(fake.st().tx_log.len(), 1);
}

#[test]
fn reconfigure_applies_and_a_failure_stays_off_the_air() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    let ctl = port.control();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        let before = port.est_airtime_ms(20);
        ctl.set_modem_config(modem(10));
        until("applied", || ctl.modem_config() == Some(modem(10))).await;
        until("rx", || port.is_in_recv_mode()).await;
        assert!(port.est_airtime_ms(20) > before);

        // A configuration the chip fails to take: the old one is not restored.
        fake.st().configure_ok = false;
        ctl.set_modem_config(modem(11));
        until("attempted", || fake.count("configure") == 3).await;
        fake.st().configure_ok = true;
        settle().await;
        assert!(!port.is_radio_ready());
        ctl.set_modem_config(modem(10));
        until("ready", || port.is_radio_ready()).await;
        assert!(port.is_in_recv_mode());
    });
    assert_eq!(ctl.modem_config(), Some(modem(10)));
}

#[test]
fn reconfigure_waits_for_tx_in_flight() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    let ctl = port.control();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.start_send_raw(&[1]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        ctl.set_modem_config(modem(9));
        settle().await;
        assert_eq!(fake.count("configure"), 1);
        fake.raise(Irq::TX_DONE);
        until("applied", || ctl.modem_config() == Some(modem(9))).await;
        assert!(matches!(
            port.take_send_outcome(),
            Some(TxOutcome::Sent { .. })
        ));
    });
}

#[test]
fn accepted_frame_goes_out_on_the_configuration_last_asked_for() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    let ctl = port.control();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        // Both requests land before the service runs.
        port.start_send_raw(&[1, 2]).unwrap();
        ctl.set_modem_config(modem(9));
        assert_eq!(
            port.shared_requests_for_test(),
            Request::TX | Request::RECONFIGURE
        );
        until("tx", || fake.mode() == Mode::Tx).await;
        assert_eq!(fake.st().tx_cfgs, [modem(9)]);
        assert_eq!(fake.count("configure"), 2);
        fake.raise(Irq::TX_DONE);
        until("rx", || port.is_in_recv_mode()).await;
        assert!(matches!(
            port.take_send_outcome(),
            Some(TxOutcome::Sent { .. })
        ));
    });
    assert_eq!(fake.st().configured, Some(modem(9)));
}

#[test]
fn rx_lost_is_rearmed_by_an_empty_drain() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    let mut buf = [0u8; MAX_TRANS_UNIT];
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.st().dio1_broken = true;
        until("rx lost", || !port.is_in_recv_mode()).await;
        fake.st().dio1_broken = false;
        settle().await;
        // Deaf until the mesh task drains: no polling of its own.
        assert!(!port.is_in_recv_mode());
        assert_eq!(fake.count("start_rx"), 1);
        assert_eq!(port.recv_raw(&mut buf), None);
        until("rx back", || port.is_in_recv_mode()).await;
        fake.deliver(&[4; 6], -80, 0);
        until("rx", || port.stats().recv == 1).await;
    });
    // Re-armed without a reconfigure.
    assert_eq!(fake.count("start_rx"), 2);
    assert_eq!(fake.count("configure"), 1);
    assert_eq!(port.recv_raw(&mut buf).map(|m| m.len), Some(6));
}

#[test]
fn rx_start_failure_is_retried_by_an_empty_drain() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.start_rx_ok = false);
    let mut buf = [0u8; MAX_TRANS_UNIT];
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        settle().await;
        assert!(!port.is_in_recv_mode());
        // Still failing: one attempt per drain, then quiet.
        assert_eq!(port.recv_raw(&mut buf), None);
        until("attempt", || fake.count("start_rx") == 2).await;
        settle().await;
        assert_eq!(fake.count("start_rx"), 2);
        fake.st().start_rx_ok = true;
        assert_eq!(port.recv_raw(&mut buf), None);
        until("rx", || port.is_in_recv_mode()).await;
    });
}

#[test]
fn noise_floor_sample_lands() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.rssi = -112);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        advance_ms(1);
        assert_eq!(port.ms_until_maintenance(1000), Some(0));
        port.maintenance(1000);
        until_advancing("floor", || port.noise_floor() == -112).await;
        assert_eq!(
            port.ms_until_maintenance(1000),
            Some(NOISE_FLOOR_INTERVAL_MS)
        );
    });
    // The first sample is read twice.
    assert_eq!(fake.count("rssi"), 16);
}

/// RSSI reads the next floor sample takes: a burst, and a second one for the first sample.
fn sample_reads(port: &RadioPort) -> usize {
    if port.noise_floor() == 0 { 16 } else { 8 }
}

#[test]
fn noise_floor_sample_blocked_while_unsettled_or_busy() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        // Right after RX entry: RSSI not settled.
        port.maintenance(0);
        settle().await;
        assert_eq!(port.noise_floor(), 0);
        assert_eq!(port.ms_until_maintenance(0), Some(5000));
        // A preamble on air: blocked too.
        advance_ms(1);
        fake.st().polled = Irq::PREAMBLE_DETECTED;
        port.maintenance(5000);
        settle().await;
        assert_eq!(port.noise_floor(), 0);
        assert_eq!(fake.count("rssi"), 0);
    });
}

/// Nine identical floor samples, one per interval from `now` = 0; returns
/// the mesh clock after them.
async fn frozen_floor(fake: &Fake, port: &mut RadioPort) -> u32 {
    let mut now = 0u32;
    for i in 1..=9 {
        advance_ms(1);
        port.maintenance(now);
        until_advancing("sample", || fake.count("rssi") == 8 * (i + 1)).await;
        now = now.wrapping_add(NOISE_FLOOR_INTERVAL_MS);
    }
    now
}

/// One maintenance pass (floor sample, then hygiene), run to the end.
async fn maintenance_pass(fake: &Fake, port: &mut RadioPort, now: u32) {
    let reads = fake.count("rssi") + sample_reads(port);
    port.maintenance(now);
    until_advancing("pass", || fake.count("rssi") == reads).await;
    settle().await;
}

#[test]
fn agc_reset_after_silence_and_frozen_floor() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        // The first pass stamps activity.
        let now = frozen_floor(&fake, &mut port).await;
        assert_eq!(fake.count("agc_reset"), 0);
        // Ten minutes of silence: the next pass resets the AGC.
        advance_ms(AGC_IDLE_RESET_MS);
        maintenance_pass(&fake, &mut port, now).await;
        assert_eq!(fake.count("agc_reset"), 1);
        until("rx", || port.is_in_recv_mode()).await;
        // Activity restamped: no second reset on the next pass.
        let now = now.wrapping_add(NOISE_FLOOR_INTERVAL_MS);
        maintenance_pass(&fake, &mut port, now).await;
        assert_eq!(fake.count("agc_reset"), 1);
    });
    assert_eq!(fake.mode(), Mode::Rx);
}

#[test]
fn agc_reset_deferred_by_traffic() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        let now = frozen_floor(&fake, &mut port).await;
        // A frame inside the silence window restamps activity on the pass
        // that would otherwise have reset.
        advance_ms(AGC_IDLE_RESET_MS - 1);
        fake.deliver(&[1], -80, 0);
        until("rx", || port.stats().recv == 1).await;
        advance_ms(2);
        maintenance_pass(&fake, &mut port, now).await;
        assert_eq!(fake.count("agc_reset"), 0);
        // Ten silent minutes from that stamp: reset.
        advance_ms(AGC_IDLE_RESET_MS);
        let now = now.wrapping_add(NOISE_FLOOR_INTERVAL_MS);
        maintenance_pass(&fake, &mut port, now).await;
        assert_eq!(fake.count("agc_reset"), 1);
    });
}

#[test]
fn agc_reset_needs_a_frozen_floor() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        // Dithering readings: silence alone is not proof.
        let mut now = 0u32;
        for i in 0..10i16 {
            fake.st().rssi = -110 - (i % 2);
            advance_ms(1);
            maintenance_pass(&fake, &mut port, now).await;
            now = now.wrapping_add(NOISE_FLOOR_INTERVAL_MS);
        }
        advance_ms(AGC_IDLE_RESET_MS);
        maintenance_pass(&fake, &mut port, now).await;
    });
    assert_eq!(fake.count("agc_reset"), 0);
}

#[test]
fn tx_start_not_raised_when_lbt_refuses() {
    let _c = clock();
    let Rig {
        wake,
        service,
        mut port,
        ..
    } = rig_with(|st| st.cad.push_back(Ok(true)));
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        assert_eq!(port.start_send_raw(&[1]), Ok(()));
        until("done", || !port.is_tx_active()).await;
    });
    assert_eq!(wake.take(), RadioEvent::TX_DONE);
}

#[test]
fn rx_gain_request_reaches_the_chip() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        let ctl = port.control();
        ctl.set_rx_boosted_gain(false);
        until("off", || fake.st().boosts == [false]).await;
        ctl.set_rx_boosted_gain(true);
        until("on", || fake.st().boosts == [false, true]).await;
    });
}

#[test]
fn rx_gain_request_ignored_when_chip_is_down() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig_with(|st| st.probe_ok = false);
    drive(service, async {
        port.control().set_rx_boosted_gain(true);
        settle().await;
    });
    assert_eq!(fake.count("set_rx_boosted"), 0);
}

#[test]
fn sleep_powers_the_chip_down_for_good() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.control().sleep();
        until("asleep", || fake.count("sleep") == 1).await;
        settle().await;
        assert!(!port.is_radio_ready());
        assert!(!port.is_in_recv_mode());
        // Nothing reaches the chip afterwards: a send fails without a CAD or TX.
        let _ = port.start_send_raw(&[1]);
        settle().await;
        port.control().set_rx_boosted_gain(true);
        port.control().set_modem_config(modem(9));
        settle().await;
    });
    assert_eq!(fake.count("sleep"), 1);
    assert_eq!(fake.count("cad"), 0);
    assert_eq!(fake.count("start_tx"), 0);
    assert_eq!(fake.count("set_rx_boosted"), 0);
    assert_eq!(fake.mode(), Mode::Off);
}

/// Power-off with a chip that never answered: done at once, and no retry follows.
#[test]
fn sleep_with_a_dead_chip_ends_the_retries() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig_with(|st| st.probe_ok = false);
    drive(service, async {
        port.control().sleep();
        until("asleep", || port.control().is_slept()).await;
        let probes = fake.count("probe");
        for _ in 0..1_000 {
            advance_ms(100);
            yield_now().await;
        }
        assert_eq!(fake.count("probe"), probes);
    });
}

// --- RX duty cycle --------------------------------------------------

/// A rig with duty cycle wanted from the start.
fn dc_rig(f: impl FnOnce(&mut State)) -> Rig {
    let r = rig_with(f);
    r.port.control().set_rx_duty_cycle(true);
    r
}

/// The watchdog period of `modem(8)` (SF8, BW 62.5 kHz, P 32): 328 ms.
const WD_MS: u64 = 328;

#[test]
fn dc_entry_uses_the_window_and_publishes_state() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = dc_rig(|_| {});
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        until("dc", || port.control().rx_duty_cycle_active()).await;
        assert!(port.is_in_recv_mode());
        // The diagnostics: the window's sleep share, and no heal yet.
        let w = dc_window(&modem(8), 1500).unwrap();
        assert_eq!(
            u32::from(port.control().dc_off_pct()),
            crate::timing::dc_off_pct(&w, 1500)
        );
        assert_eq!(port.control().dc_heals(), 0);
    });
    assert_eq!(
        fake.st().calls[..4],
        ["probe", "init", "configure", "start_dc"]
    );
    assert_eq!(fake.count("start_rx"), 0);
    assert_eq!(fake.st().dc_windows, [dc_window(&modem(8), 1500).unwrap()]);
    assert_eq!(
        port.control().rx_duty_cycle_fallback(),
        crate::DcFallback::None
    );
}

#[test]
fn dc_not_wanted_stays_continuous() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        settle().await;
        assert!(!port.control().rx_duty_cycle_active());
        assert_eq!(port.control().dc_off_pct(), 0);
    });
    assert_eq!(fake.count("start_dc"), 0);
    assert_eq!(
        port.control().rx_duty_cycle_fallback(),
        crate::DcFallback::None
    );
}

#[test]
fn dc_falls_back_with_a_reason() {
    use crate::DcFallback::*;
    type Case = (fn(&mut State), crate::DcFallback);
    let cases: [Case; 3] = [
        (|s| s.dc_wake_us = 0, ChipUnsupported),
        (|s| s.dc_wake_us = 200_000, WakeOverBudget),
        (|s| s.dc_ok = false, ChipUnsupported),
    ];
    for (tweak, why) in cases {
        let _c = clock();
        let Rig {
            fake,
            service,
            port,
            ..
        } = dc_rig(tweak);
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            until("rx", || fake.mode() == Mode::Rx).await;
            settle().await;
            assert!(!port.control().rx_duty_cycle_active());
            assert!(port.is_in_recv_mode());
        });
        assert_eq!(port.control().rx_duty_cycle_fallback(), why);
        assert_eq!(fake.count("start_rx"), 1);
        assert_eq!(fake.count("start_dc"), 0);
    }
}

#[test]
fn dc_falls_back_on_a_short_preamble() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = dc_rig(|_| {});
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        // SF9 has a 16-symbol preamble: no guaranteed catch.
        port.control().set_modem_config(modem(9));
        until("continuous", || fake.count("start_rx") == 1).await;
        settle().await;
        assert!(!port.control().rx_duty_cycle_active());
        assert_eq!(
            port.control().rx_duty_cycle_fallback(),
            crate::DcFallback::PreambleTooShort
        );
        // Back to SF8: duty cycle again, the reason cleared.
        port.control().set_modem_config(modem(8));
        until("dc again", || port.control().rx_duty_cycle_active()).await;
        assert_eq!(
            port.control().rx_duty_cycle_fallback(),
            crate::DcFallback::None
        );
    });
}

#[test]
fn dc_toggle_rearms_without_other_traffic() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    drive(service, async {
        until("rx", || fake.count("start_rx") == 1).await;
        port.control().set_rx_duty_cycle(true);
        until("dc", || port.control().rx_duty_cycle_active()).await;
        port.control().set_rx_duty_cycle(false);
        until("off", || !port.control().rx_duty_cycle_active()).await;
        assert_eq!(fake.count("start_rx"), 2);
        assert_eq!(fake.mode(), Mode::Rx);
    });
}

#[test]
fn dc_watchdog_restarts_after_two_parked_ticks() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = dc_rig(|s| s.parked = true);
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        settle().await;
        // Strike one: nothing happens yet.
        advance_ms(WD_MS);
        until("tick 1", || fake.count("dc_parked") == 1).await;
        settle().await;
        assert_eq!(port.control().dc_restarts(), 0);
        assert_eq!(fake.count("start_dc"), 1);
        // Strike two restarts the cycle.
        advance_ms(WD_MS);
        until("tick 2", || fake.count("start_dc") == 2).await;
        assert_eq!(port.control().dc_restarts(), 1);
        assert!(port.control().rx_duty_cycle_active());
    });
}

#[test]
fn dc_watchdog_strikes_reset_when_not_parked() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = dc_rig(|s| s.parked = true);
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        settle().await;
        advance_ms(WD_MS);
        until("tick 1", || fake.count("dc_parked") == 1).await;
        settle().await;
        // One clean tick resets the strike.
        fake.st().parked = false;
        advance_ms(WD_MS);
        until("tick 2", || fake.count("dc_parked") == 2).await;
        settle().await;
        fake.st().parked = true;
        advance_ms(WD_MS);
        until("tick 3", || fake.count("dc_parked") == 3).await;
        settle().await;
        assert_eq!(port.control().dc_restarts(), 0);
        assert_eq!(fake.count("start_dc"), 1);
    });
}

#[test]
fn dc_watchdog_ignores_a_latched_header() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = dc_rig(|s| s.parked = true);
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        settle().await;
        // HEADER_VALID on DIO1 latches the gate; the chip is mid-packet.
        fake.raise(Irq::HEADER_VALID);
        settle().await;
        for _ in 0..3 {
            advance_ms(WD_MS);
            settle().await;
        }
        assert_eq!(fake.count("dc_parked"), 0);
        assert_eq!(port.control().dc_restarts(), 0);
    });
}

#[test]
fn dc_rx_done_delivers_and_rearms() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|_| {});
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        fake.deliver(&[7, 8], -90, 20);
        until("re-armed", || fake.count("start_dc") == 2).await;
        assert!(port.control().rx_duty_cycle_active());
        let mut buf = [0u8; 255];
        assert!(port.recv_raw(&mut buf).is_some());
        // RX_DONE is not a duty-cycle restart.
        assert_eq!(port.control().dc_restarts(), 0);
    });
}

#[test]
fn dc_timeout_counts_a_restart_and_rearms() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = dc_rig(|_| {});
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        fake.raise(Irq::TIMEOUT);
        until("re-armed", || fake.count("start_dc") == 2).await;
        assert_eq!(port.control().dc_restarts(), 1);
        assert!(port.control().rx_duty_cycle_active());
    });
}

/// An empty read with duty cycle running (a status the driver could not trust) must re-enter RX
/// and be counted, not leave the receiver off.
#[test]
fn dc_empty_read_reenters_rx_and_is_counted() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = dc_rig(|_| {});
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        fake.st().empty_reads = 1;
        fake.raise(Irq::RX_DONE);
        until("re-armed", || fake.count("start_dc") == 2).await;
        assert_eq!(port.control().dc_empty_reads(), 1);
        assert!(port.control().rx_duty_cycle_active());
        assert!(port.is_in_recv_mode());
    });
}

/// Continuous RX keeps the old behaviour: an empty read stops servicing DIO1.
#[test]
fn continuous_empty_read_leaves_rx() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    drive(service, async {
        until("rx", || fake.mode() == Mode::Rx).await;
        fake.st().empty_reads = 1;
        fake.raise(Irq::RX_DONE);
        settle().await;
        assert_eq!(port.control().dc_empty_reads(), 0);
        assert!(!port.is_in_recv_mode());
    });
}

#[test]
fn continuous_timeout_is_not_a_dc_restart() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.raise(Irq::TIMEOUT);
        until("re-armed", || fake.count("start_rx") == 2).await;
    });
    assert_eq!(port.control().dc_restarts(), 0);
}

#[test]
fn dc_skips_the_rssi_interference_check() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|s| s.rssi = -60);
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        port.trigger_noise_floor_calibrate(14);
        port.is_receiving();
        settle().await;
        assert!(!port.is_receiving());
    });
    // The chip sleeps between windows: no RSSI read at all.
    assert_eq!(fake.count("rssi"), 0);
}

#[test]
fn dc_tx_checks_listens_sends_and_rearms() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|_| {});
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        assert_eq!(port.start_send_raw(&[1, 2, 3]), Ok(()));
        until("tx", || fake.mode() == Mode::Tx).await;
        assert!(!port.control().rx_duty_cycle_active());
        advance_ms(150);
        fake.raise(Irq::TX_DONE);
        until("tx end", || !port.is_tx_active()).await;
        assert!(port.control().rx_duty_cycle_active());
        assert_eq!(
            port.take_send_outcome(),
            Some(TxOutcome::Sent { airtime_ms: 150 })
        );
    });
    let calls = fake.st().calls.clone();
    assert_eq!(calls[calls.len() - 3..], ["cad", "start_tx", "start_dc"]);
}

#[test]
fn dc_tx_refused_while_a_header_is_latched() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|_| {});
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        fake.raise(Irq::HEADER_VALID);
        settle().await;
        assert_eq!(port.start_send_raw(&[1]), Ok(()));
        until("done", || !port.is_tx_active()).await;
        assert_eq!(port.take_send_outcome(), Some(TxOutcome::Gated));
    });
    assert_eq!(fake.count("cad"), 0);
}

#[test]
fn dc_floor_sample_wakes_the_chip_and_rearms() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|s| s.rssi = -112);
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        advance_ms(1);
        port.maintenance(1000);
        until_advancing("floor", || port.noise_floor() == -112).await;
        until("dc again", || fake.count("start_dc") == 2).await;
        assert!(port.control().rx_duty_cycle_active());
        assert_eq!(port.control().dc_restarts(), 0);
    });
    let calls = fake.st().calls.clone();
    let tail: Vec<_> = calls[calls.iter().position(|c| *c == "start_dc").unwrap()..].to_vec();
    // Checked once, before the first of the two readings that a seed takes.
    let mut want = std::vec!["start_dc", "start_rx", "check"];
    want.extend([&"rssi"; 16]);
    want.push("start_dc");
    assert_eq!(tail[..want.len()], want[..]);
}

#[test]
fn dc_floor_sample_meeting_a_signal_stays_continuous_then_resumes() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|s| s.polled_after_rx = Irq::PREAMBLE_DETECTED);
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        advance_ms(1);
        port.maintenance(1000);
        until_advancing("abandoned", || {
            shared.cad.lock(|c| c.borrow().bursts.abandoned) == 1
        })
        .await;
        settle().await;
        // Abandoned at once; nothing folded into the floor, chip left receiving.
        assert_eq!(fake.count("rssi"), 0);
        assert_eq!(port.noise_floor(), 0);
        assert!(!port.control().rx_duty_cycle_active());
        assert_eq!(fake.mode(), Mode::Rx);
        // The signal ends: the watchdog resumes duty cycle.
        {
            let mut st = fake.st();
            st.polled_after_rx = Irq::empty();
            st.polled = Irq::empty();
        }
        advance_ms(WD_MS);
        settle().await;
        until("resumed", || fake.count("start_dc") == 2).await;
        assert!(port.control().rx_duty_cycle_active());
    });
}

#[test]
fn dc_recover_and_agc_reset_rearm_duty_cycle() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = dc_rig(|_| {});
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        let mut port = port;
        port.recover_rx_state();
        until("recovered", || fake.count("start_dc") == 2).await;
        assert!(port.control().rx_duty_cycle_active());
        port.control().set_modem_config(modem(7));
        until("reconfigured", || fake.count("start_dc") == 3).await;
        assert!(port.control().rx_duty_cycle_active());
    });
}

#[test]
fn dc_agc_reset_rearms() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|s| s.rssi = -112);
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        let mut now = 0u32;
        // Nine identical samples, each woken from and returned to duty cycle.
        for i in 1..=9 {
            advance_ms(1);
            port.maintenance(now);
            until_advancing("sample", || fake.count("rssi") == 8 * (i + 1)).await;
            until("dc", || port.control().rx_duty_cycle_active()).await;
            now = now.wrapping_add(NOISE_FLOOR_INTERVAL_MS);
        }
        advance_ms(AGC_IDLE_RESET_MS);
        port.maintenance(now);
        until_advancing("agc", || fake.count("agc_reset") == 1).await;
        until("dc", || fake.count("start_dc") >= 11).await;
        assert!(port.control().rx_duty_cycle_active());
    });
}

// --- adaptive CAD -----------------------------------------------------

fn probe_cfg(interval_s: u8) -> CadConfig {
    CadConfig {
        auto: false,
        offset: 0,
        probe_interval_s: interval_s,
        busycap_pct: 0,
        stored_base: 0,
    }
}

/// A rig that probes every 10 s.
fn probe_rig(f: impl FnOnce(&mut State)) -> Rig {
    let r = rig_with(f);
    r.port.control().set_cad_config(probe_cfg(10));
    r
}

/// Run one floor sample from `now` and wait for it to land.
async fn floor_sample(fake: &Fake, port: &mut RadioPort, now: u32) {
    let reads = fake.count("rssi") + sample_reads(port);
    advance_ms(1);
    port.maintenance(now);
    until_advancing("sample", || fake.count("rssi") == reads).await;
}

fn level_stats(shared: &RadioShared, level: i8) -> crate::cad::LevelStats {
    shared.cad.lock(|c| c.borrow().ctl.stats(level))
}

fn pending(shared: &RadioShared) -> Option<i8> {
    shared.cad.lock(|c| c.borrow().ctl.pending_level())
}

#[test]
fn probe_free_records_adapts_and_rearms() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| s.rssi = -112);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("probe", || fake.count("start_rx") == 2).await;
        let (p, timeout) = fake.st().probe_log[0];
        // base 22 + the first sweep level, under the driver clamp.
        assert_eq!(p.det_min, CAD_DET_MIN);
        assert_eq!(p.symbols, 4);
        assert_eq!(timeout, max_payload_ms(8, 62_500));
        let level = p.det_peak as i8 - 22;
        let st = level_stats(shared, level);
        assert_eq!((st.probes, st.busy), (1, 0));
        assert_eq!(pending(shared), None);
        assert_eq!(fake.mode(), Mode::Rx);
    });
    // A probe is not a transmission.
    assert_eq!(fake.count("start_tx"), 0);
}

#[test]
fn probe_busy_then_packet_is_a_true_positive() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.probe.push_back(Ok(CadProbe::Busy));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("pending", || pending(shared).is_some()).await;
        let level = pending(shared).unwrap();
        // The probe's RX is running: not re-entered, not duty-cycled.
        assert_eq!(fake.count("start_rx"), 1);
        assert!(port.is_in_recv_mode());
        fake.deliver(&[9], -80, 8);
        until("resolved", || pending(shared).is_none()).await;
        let st = level_stats(shared, level);
        assert_eq!((st.probes, st.busy, st.tp, st.fp), (1, 1, 1, 0));
        // The frame is delivered and RX re-entered.
        until("re-entered", || fake.count("start_rx") == 2).await;
        let mut buf = [0u8; 255];
        assert_eq!(port.recv_raw(&mut buf).map(|m| m.len), Some(1));
    });
}

#[test]
fn probe_busy_then_crc_error_is_still_a_packet() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.probe.push_back(Ok(CadProbe::Busy));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("pending", || pending(shared).is_some()).await;
        let level = pending(shared).unwrap();
        fake.raise(Irq::CRC_ERR);
        until("resolved", || pending(shared).is_none()).await;
        assert_eq!(level_stats(shared, level).tp, 1);
        until("re-entered", || fake.count("start_rx") == 2).await;
    });
}

#[test]
fn probe_busy_then_timeout_is_a_false_positive() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.probe.push_back(Ok(CadProbe::Busy));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("pending", || pending(shared).is_some()).await;
        let level = pending(shared).unwrap();
        fake.raise(Irq::TIMEOUT);
        until("resolved", || pending(shared).is_none()).await;
        let st = level_stats(shared, level);
        assert_eq!((st.probes, st.busy, st.tp, st.fp), (1, 1, 0, 1));
        until("re-entered", || fake.count("start_rx") == 2).await;
    });
}

#[test]
fn probe_deadline_withdraws_the_sample() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.probe.push_back(Ok(CadProbe::Busy));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("pending", || pending(shared).is_some()).await;
        let level = pending(shared).unwrap();
        settle().await;
        // Just short of the chip's timeout plus slack: still waiting.
        advance_ms(u64::from(max_payload_ms(8, 62_500)) + 90);
        settle().await;
        assert!(pending(shared).is_some());
        advance_ms(20);
        until("withdrawn", || pending(shared).is_none()).await;
        let st = level_stats(shared, level);
        assert_eq!((st.probes, st.busy, st.tp, st.fp), (0, 0, 0, 0));
        until("re-entered", || fake.count("start_rx") == 2).await;
    });
}

#[test]
fn probe_unresolved_by_tx() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.probe.push_back(Ok(CadProbe::Busy));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("pending", || pending(shared).is_some()).await;
        let level = pending(shared).unwrap();
        // The gate is closed: probing is not gated, a transmit would be.
        assert_eq!(port.start_send_raw(&[1]), Ok(()));
        until("tx", || fake.mode() == Mode::Tx).await;
        assert_eq!(pending(shared), None);
        assert_eq!(
            level_stats(shared, level),
            crate::cad::LevelStats::default()
        );
        fake.raise(Irq::TX_DONE);
        until("tx end", || !port.is_tx_active()).await;
    });
}

#[test]
fn probe_unresolved_by_reconfigure_and_recover() {
    for how in 0..2 {
        let _c = clock();
        let Rig {
            shared,
            fake,
            service,
            mut port,
            ..
        } = probe_rig(|s| {
            s.rssi = -112;
            s.probe.push_back(Ok(CadProbe::Busy));
        });
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            floor_sample(&fake, &mut port, 0).await;
            until("pending", || pending(shared).is_some()).await;
            let level = pending(shared).unwrap();
            if how == 0 {
                port.control().set_modem_config(modem(7));
            } else {
                port.recover_rx_state();
            }
            until("withdrawn", || pending(shared).is_none()).await;
            assert_eq!(
                level_stats(shared, level),
                crate::cad::LevelStats::default()
            );
            until("re-entered", || fake.count("start_rx") == 2).await;
        });
    }
}

#[test]
fn probe_is_skipped_when_off_visiting_unsupported_or_not_quiet() {
    // Interval 0: no probing.
    {
        let _c = clock();
        let Rig {
            fake,
            service,
            mut port,
            ..
        } = rig_with(|s| s.rssi = -112);
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            floor_sample(&fake, &mut port, 0).await;
            settle().await;
        });
        assert_eq!(fake.count("cad_probe"), 0);
    }
    // Visiting.
    {
        let _c = clock();
        let Rig {
            fake,
            service,
            mut port,
            ..
        } = probe_rig(|s| s.rssi = -112);
        port.control().cad_begin_visit(true);
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            floor_sample(&fake, &mut port, 0).await;
            settle().await;
        });
        assert_eq!(fake.count("cad_probe"), 0);
    }
    // The chip has no driver clamps: no probe support.
    {
        let _c = clock();
        let Rig {
            shared,
            fake,
            service,
            mut port,
            ..
        } = probe_rig(|s| {
            s.rssi = -112;
            s.pmin = 0;
            s.pmax = 0;
        });
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            floor_sample(&fake, &mut port, 0).await;
            settle().await;
        });
        assert_eq!(fake.count("cad_probe"), 0);
        assert!(!shared.cad.lock(|c| c.borrow().probe_supported));
    }
    // A loud sample is not a quiet channel (judged against the seeded floor).
    {
        let _c = clock();
        let Rig {
            fake,
            service,
            mut port,
            ..
        } = probe_rig(|s| s.rssi = -112);
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            floor_sample(&fake, &mut port, 0).await;
            until("probed", || fake.count("cad_probe") == 1).await;
            fake.st().rssi = -100;
            floor_sample(&fake, &mut port, 10_000).await;
            settle().await;
        });
        assert_eq!(fake.count("cad_probe"), 1);
    }
}

#[test]
fn probe_is_skipped_while_one_is_pending() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.probe.push_back(Ok(CadProbe::Busy));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("pending", || pending(shared).is_some()).await;
        // The next sample is held off while the probe RX runs.
        advance_ms(1);
        port.maintenance(10_000);
        settle().await;
        assert_eq!(fake.count("rssi"), 16);
        assert_eq!(fake.count("cad_probe"), 1);
    });
}

#[test]
fn probe_is_skipped_when_a_signal_appears_after_the_burst() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.preamble_after = Some(16);
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        settle().await;
    });
    assert_eq!(fake.count("cad_probe"), 0);
}

#[test]
fn probe_unsupported_is_remembered() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.probe.push_back(Ok(CadProbe::Unsupported));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("re-armed", || fake.count("start_rx") == 2).await;
        assert!(!shared.cad.lock(|c| c.borrow().probe_supported));
        assert_eq!(level_stats(shared, -3), crate::cad::LevelStats::default());
    });
}

#[test]
fn probe_error_rearms_without_booking() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.probe.push_back(Err(FakeErr::Bus));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("re-armed", || fake.count("start_rx") == 2).await;
        let total: u16 = (-8..=12).map(|l| level_stats(shared, l).probes).sum();
        assert_eq!(total, 0);
    });
}

#[test]
fn probe_runs_while_the_tx_gate_is_closed() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| s.rssi = -112);
    port.control().set_tx_open(false);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("probed", || fake.count("cad_probe") == 1).await;
    });
    assert_eq!(fake.count("start_tx"), 0);
}

#[test]
fn probe_from_duty_cycle_rearms_duty_cycle() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| s.rssi = -112);
    port.control().set_rx_duty_cycle(true);
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("probed", || fake.count("cad_probe") == 1).await;
        until("dc again", || fake.count("start_dc") == 2).await;
        assert!(port.control().rx_duty_cycle_active());
    });
}

#[test]
fn burst_counters_follow_the_samples() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.rssi = -112);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        settle().await;
        let b = shared.cad.lock(|c| c.borrow().bursts);
        assert_eq!(
            (
                b.bursts,
                b.reads_ok,
                b.degenerate,
                b.spread_sum,
                b.abandoned
            ),
            // The first sample is two bursts, of which the second counts.
            (1, 16, 1, 0, 0)
        );
        // A preamble mid-burst abandons it.
        fake.st().preamble_after = Some(19);
        advance_ms(1);
        port.maintenance(NOISE_FLOOR_INTERVAL_MS);
        until_advancing("abandoned", || {
            shared.cad.lock(|c| c.borrow().bursts.abandoned) == 1
        })
        .await;
        let b = shared.cad.lock(|c| c.borrow().bursts);
        assert_eq!((b.bursts, b.reads_ok, b.abandoned), (1, 19, 1));
    });
}

#[test]
fn the_statistics_do_not_fade_with_time() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| s.rssi = -112);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("probed", || fake.count("cad_probe") == 1).await;
        settle().await;
        shared.cad.lock(|c| {
            let mut c = c.borrow_mut();
            for _ in 0..8 {
                c.ctl.record_probe(2, true);
            }
        });
        port.maintenance(5);
        settle().await;
        advance_ms(24 * 3600 * 1000);
        port.maintenance(6);
        settle().await;
        assert_eq!(level_stats(shared, 2).probes, 8);
    });
}

#[test]
fn lbt_uses_the_adaptive_peak() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    let mut cfg = probe_cfg(0);
    cfg.offset = 3;
    assert_eq!(port.control().set_cad_config(cfg), (3, 0));
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        assert_eq!(port.control().cad_offset_base(), (3, 22));
        for _ in 0..3 {
            port.start_send_raw(&[1]).unwrap();
            until("tx", || fake.mode() == Mode::Tx).await;
            fake.raise(Irq::TX_DONE);
            until("tx end", || !port.is_tx_active()).await;
            if fake.st().cad_log.len() == 1 {
                // A visit uses its own offset: 0 on a new preset.
                port.control().cad_begin_visit(true);
            } else {
                port.control().cad_end_visit();
                let st = port
                    .control()
                    .set_cad_config(CadConfig { offset: 12, ..cfg });
                assert_eq!(st, (12, 22));
            }
        }
    });
    let peaks: Vec<u8> = fake.st().cad_log.iter().map(|p| p.det_peak).collect();
    // 22+3, visiting 22+0, then 22+12 = 34.
    assert_eq!(peaks, [25, 22, 34]);
}

#[test]
fn lbt_peak_is_clamped_and_override_wins() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.pmax = 30);
    let mut cfg = probe_cfg(0);
    cfg.offset = 12;
    port.control().set_cad_config(cfg);
    let over = CadParams {
        det_peak: 40,
        det_min: 9,
        symbols: 2,
    };
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.start_send_raw(&[1]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        fake.raise(Irq::TX_DONE);
        until("tx end", || !port.is_tx_active()).await;
        port.control().set_cad_params(Some(over));
        port.on_send_finished();
        port.start_send_raw(&[1]).unwrap();
        until("tx 2", || fake.mode() == Mode::Tx).await;
        fake.raise(Irq::TX_DONE);
        until("tx end 2", || !port.is_tx_active()).await;
    });
    let log = fake.st().cad_log.clone();
    // 22+12 under pmax 30, then the override untouched.
    assert_eq!(log[0].det_peak, 30);
    assert_eq!(log[1], over);
}

#[test]
fn modem_base_change_reanchors_the_offset_and_writes_the_shadow() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        port,
        ..
    } = rig();
    let mut cfg = probe_cfg(0);
    cfg.offset = 3;
    port.control().set_cad_config(cfg);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        // First configuration: base 22 is taken over, nothing to shift.
        assert_eq!(port.control().cad_offset_base(), (3, 22));
        assert_eq!(
            shared.cad.lock(|c| {
                let h = *c.borrow().ctl.hw();
                (h.base, h.pmin, h.pmax)
            }),
            (22, 12, 48)
        );
        // A new modem config with base 26: the peak (25) is kept.
        {
            let mut st = fake.st();
            st.base = 26;
            st.pmin = 14;
            st.pmax = 40;
        }
        port.control().set_modem_config(modem(9));
        until("re-anchored", || {
            port.control().cad_offset_base() == (-1, 26)
        })
        .await;
        assert_eq!(
            shared.cad.lock(|c| {
                let c = c.borrow();
                let h = *c.ctl.hw();
                (h.base, h.pmin, h.pmax, h.programmed)
            }),
            (26, 14, 40, -1)
        );
        // The same base again changes nothing.
        port.control().set_modem_config(modem(10));
        until("applied", || fake.st().configured == Some(modem(10))).await;
        settle().await;
        assert_eq!(port.control().cad_offset_base(), (-1, 26));
    });
}

#[test]
fn first_configuration_reanchors_from_the_stored_base() {
    let _c = clock();
    let Rig { service, port, .. } = rig();
    // The offset 2 was learned against base 20; the chip says 22.
    let mut cfg = probe_cfg(0);
    cfg.offset = 2;
    cfg.stored_base = 20;
    port.control().set_cad_config(cfg);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        assert_eq!(port.control().cad_offset_base(), (0, 22));
    });
}

// --- review fixes ----------------------------------------------------------------

#[test]
fn dc_floor_sample_does_not_rearm_over_a_late_frame() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|s| {
        s.rssi = -112;
        // A preamble right after the burst's last read: no status read in between.
        s.preamble_after = Some(16);
    });
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        advance_ms(1);
        port.maintenance(1000);
        until_advancing("floor", || port.noise_floor() == -112).await;
        settle().await;
        // The frame is not aborted: continuous RX, duty cycle not re-entered.
        assert_eq!(fake.count("start_dc"), 1);
        assert!(!port.control().rx_duty_cycle_active());
        assert_eq!(fake.mode(), Mode::Rx);
        // Once it is over, the watchdog resumes duty cycle.
        fake.st().polled = Irq::empty();
        advance_ms(WD_MS + 300);
        until("resumed", || fake.count("start_dc") == 2).await;
    });
}

#[test]
fn probe_deadline_waits_for_a_frame_in_flight() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.probe.push_back(Ok(CadProbe::Busy));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("pending", || pending(shared).is_some()).await;
        let level = pending(shared).unwrap();
        settle().await;
        // A frame starts just before the deadline. HEADER_VALID stops the
        // chip's own timer: no TIMEOUT will come.
        advance_ms(u64::from(max_payload_ms(8, 62_500)) + 50);
        settle().await;
        assert!(pending(shared).is_some());
        fake.raise(Irq::HEADER_VALID);
        settle().await;
        advance_ms(100);
        settle().await;
        assert!(pending(shared).is_some());
        assert_eq!(fake.count("start_rx"), 1);
        fake.deliver(&[1, 2], -90, 8);
        until("resolved", || pending(shared).is_none()).await;
        assert_eq!(level_stats(shared, level).tp, 1);
        until("re-entered", || fake.count("start_rx") == 2).await;
    });
}

#[test]
fn probe_deadline_gives_up_after_the_latch_bound() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.probe.push_back(Ok(CadProbe::Busy));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("pending", || pending(shared).is_some()).await;
        settle().await;
        let bound = u64::from(max_payload_ms(8, 62_500));
        advance_ms(bound + 50);
        settle().await;
        fake.raise(Irq::HEADER_VALID);
        settle().await;
        advance_ms(100);
        settle().await;
        assert!(pending(shared).is_some());
        // The frame never ended: the extension is bounded.
        advance_ms(bound + 150);
        until("withdrawn", || pending(shared).is_none()).await;
        until("re-entered", || fake.count("start_rx") == 2).await;
    });
}

#[test]
fn pending_probe_is_not_cut_short_by_the_dc_watchdog() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|s| {
        s.rssi = -112;
        s.polled_after_rx = Irq::PREAMBLE_DETECTED;
        s.probe.push_back(Ok(CadProbe::Busy));
    });
    port.control().set_cad_config(probe_cfg(10));
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        advance_ms(1);
        port.maintenance(0);
        // The first sample meets a signal: continuous RX, resume pending.
        until_advancing("abandoned", || {
            shared.cad.lock(|c| c.borrow().bursts.abandoned) == 1
        })
        .await;
        {
            let mut st = fake.st();
            st.polled_after_rx = Irq::empty();
            st.polled = Irq::empty();
        }
        // The retry sample (still before the watchdog) starts a Busy probe.
        advance_ms(1);
        port.maintenance(5000);
        until_advancing("pending", || pending(shared).is_some()).await;
        settle().await;
        advance_ms(WD_MS * 3);
        settle().await;
        assert!(pending(shared).is_some());
        assert_eq!(fake.count("start_dc"), 1);
        fake.raise(Irq::TIMEOUT);
        until("timeout", || pending(shared).is_none()).await;
        let total_fp: u16 = (-8..=12).map(|l| level_stats(shared, l).fp).sum();
        assert_eq!(total_fp, 1);
    });
}

#[test]
fn header_error_alone_does_not_resolve_a_probe() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.probe.push_back(Ok(CadProbe::Busy));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("pending", || pending(shared).is_some()).await;
        settle().await;
        fake.raise(Irq::HEADER_ERR);
        settle().await;
        assert!(pending(shared).is_some());
        assert_eq!(fake.count("start_rx"), 1);
    });
}

#[test]
fn unsupported_probe_survives_a_reconfigure() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.rssi = -112;
        s.probe.push_back(Ok(CadProbe::Unsupported));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("re-armed", || fake.count("start_rx") == 2).await;
        assert!(!shared.cad.lock(|c| c.borrow().probe_supported));
        port.control().set_modem_config(modem(9));
        until("applied", || fake.st().configured == Some(modem(9))).await;
        settle().await;
        assert!(!shared.cad.lock(|c| c.borrow().probe_supported));
    });
}

#[test]
fn recalibrate_runs_then_returns_to_rx() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig_with(|s| s.image_cal = true);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        let ctl = port.control();
        assert!(ctl.image_cal_supported());
        assert_eq!(ctl.recal_count(), 0);
        ctl.recalibrate();
        until("count", || ctl.recal_count() == 1).await;
        assert!(port.is_in_recv_mode());
    });
    assert_eq!(fake.mode(), Mode::Rx);
    let calls = fake.st().calls.clone();
    let at = calls.iter().position(|c| *c == "recalibrate").unwrap();
    assert_eq!(calls[at + 1], "start_rx");
}

#[test]
fn recalibrate_failure_reapplies_the_configuration_and_retries_a_bounded_number_of_times() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig_with(|s| {
        s.image_cal = true;
        s.recal_ok = false;
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        let ctl = port.control();
        ctl.recalibrate();
        until("fail 1", || ctl.recal_failures() == 1).await;
        // Each later request retries; the third failure drops it.
        ctl.set_rx_boosted_gain(true);
        until("fail 2", || ctl.recal_failures() == 2).await;
        ctl.set_rx_boosted_gain(true);
        until("fail 3", || ctl.recal_failures() == 3).await;
        ctl.set_rx_boosted_gain(true);
        settle().await;
        assert_eq!(ctl.recal_failures(), 3);
        assert_eq!(ctl.recal_count(), 0);
        assert!(port.is_in_recv_mode());
    });
    assert_eq!(fake.count("recalibrate"), 3);
    assert_eq!(fake.count("configure"), 4);
    assert_eq!(fake.mode(), Mode::Rx);
}

#[test]
fn recalibrate_succeeds_on_a_retry() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig_with(|s| {
        s.image_cal = true;
        s.recal_ok = false;
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        let ctl = port.control();
        ctl.recalibrate();
        until("fail", || ctl.recal_failures() == 1).await;
        fake.st().recal_ok = true;
        ctl.set_rx_boosted_gain(true);
        until("count", || ctl.recal_count() == 1).await;
        assert_eq!(ctl.recal_failures(), 1);
    });
}

#[test]
fn recalibrate_waits_while_a_frame_is_arriving() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.image_cal = true);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.raise(Irq::HEADER_VALID);
        until("latched", || port.is_receiving()).await;
        let ctl = port.control();
        ctl.recalibrate();
        settle().await;
        assert_eq!(fake.count("recalibrate"), 0);
        assert_eq!(ctl.recal_count(), 0);
        // The gate times out; the next request of any kind retries.
        advance_ms(3663);
        until("released", || !port.is_receiving()).await;
        ctl.set_rx_boosted_gain(true);
        until("count", || ctl.recal_count() == 1).await;
    });
    assert_eq!(fake.count("recalibrate"), 1);
}

#[test]
fn recalibrate_is_skipped_without_the_capability() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        let ctl = port.control();
        assert!(!ctl.image_cal_supported());
        ctl.recalibrate();
        settle().await;
        assert_eq!(ctl.recal_count(), 0);
    });
    assert_eq!(fake.count("recalibrate"), 0);
}

/// A CAD probe that heard something listens for a frame until its deadline. The recalibration must
/// not cut that short, or the probe would have no outcome.
#[test]
fn recalibrate_waits_for_the_outcome_of_a_cad_probe() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| {
        s.image_cal = true;
        s.rssi = -112;
        s.probe.push_back(Ok(CadProbe::Busy));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        floor_sample(&fake, &mut port, 0).await;
        until("pending", || pending(shared).is_some()).await;
        let ctl = port.control();
        ctl.recalibrate();
        settle().await;
        assert_eq!(fake.count("recalibrate"), 0);
        assert!(pending(shared).is_some());
        advance_ms(u64::from(max_payload_ms(8, 62_500)) + 110);
        until("count", || ctl.recal_count() == 1).await;
        assert!(pending(shared).is_none() && port.is_in_recv_mode());
    });
    assert_eq!(fake.count("recalibrate"), 1);
}

#[test]
fn recalibrate_waits_for_the_end_of_a_transmit() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.image_cal = true);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.start_send_raw(&[1, 2, 3]).unwrap();
        until("on air", || fake.mode() == Mode::Tx).await;
        let ctl = port.control();
        ctl.recalibrate();
        settle().await;
        assert_eq!(fake.count("recalibrate"), 0);
        fake.raise(Irq::TX_DONE);
        until("count", || ctl.recal_count() == 1).await;
        assert!(port.is_in_recv_mode());
    });
    assert_eq!(fake.count("recalibrate"), 1);
}

#[cfg(feature = "dmg-test")]
mod dmg_test {
    use super::*;

    const FRAME: [u8; 40] = [0x33; 40];

    fn clean_rig(capture: bool, pct: u8) -> (Rig, crate::port::RadioControl) {
        let (rig, _slot) = damaged_rig();
        fake_clean(&rig);
        let ctl = rig.port.control();
        assert!(ctl.set_damaged_capture(capture));
        assert_eq!(ctl.dmg_test(Some(pct)).map(|t| t.0), Some(pct));
        (rig, ctl)
    }

    fn fake_clean(rig: &Rig) {
        rig.fake.st().damaged = false;
    }

    #[test]
    fn a_clean_frame_is_corrupted_into_the_slot_when_chosen() {
        let _c = clock();
        let (
            Rig {
                fake,
                wake,
                service,
                mut port,
                ..
            },
            ctl,
        ) = clean_rig(true, 100);
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            fake.deliver(&FRAME, -70, 8);
            until("captured", || ctl.damaged_stats().0 == 1).await;
        });
        assert_eq!(ctl.dmg_test(None), Some((100, 1)));
        assert_eq!(port.stats().recv, 0);
        assert_eq!(port.stats().recv_errors, 0, "real errors only");
        assert_eq!(wake.take(), RadioEvent::RX);
        let mut buf = [0u8; MAX_TRANS_UNIT];
        assert_eq!(port.recv_raw(&mut buf), None);
        let meta = ctl.take_damaged(&mut buf).unwrap();
        assert_eq!((meta.len, meta.snr_q4, meta.rssi_dbm), (40, 8, -70));
        let bits: u32 = buf[..40]
            .iter()
            .zip(&FRAME)
            .map(|(a, b)| (a ^ b).count_ones())
            .sum();
        assert!((4..=8).contains(&bits), "{bits}");
    }

    #[test]
    fn nothing_is_corrupted_with_capture_off() {
        let _c = clock();
        let (
            Rig {
                fake,
                service,
                mut port,
                ..
            },
            ctl,
        ) = clean_rig(false, 100);
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            for n in 1..=5 {
                fake.deliver(&FRAME, -70, 8);
                until("rx", || port.stats().recv == n).await;
            }
        });
        assert_eq!(ctl.dmg_test(None), Some((100, 0)));
        assert_eq!(ctl.damaged_stats(), (0, 0));
        let mut buf = [0u8; MAX_TRANS_UNIT];
        assert_eq!(ctl.take_damaged(&mut buf), None);
        assert_eq!(port.recv_raw(&mut buf).map(|m| m.len), Some(40));
        assert_eq!(&buf[..40], &FRAME, "delivered intact");
    }

    #[test]
    fn a_share_of_clean_frames_is_diverted_and_the_rest_delivered() {
        let _c = clock();
        let (
            Rig {
                fake,
                service,
                mut port,
                ..
            },
            ctl,
        ) = clean_rig(true, 50);
        let mut buf = [0u8; MAX_TRANS_UNIT];
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            for n in 1..=100u32 {
                fake.deliver(&FRAME, -70, 8);
                until("handled", || port.stats().recv + ctl.damaged_stats().0 == n).await;
                // Empty both so neither the slot nor the queue fills.
                let _ = ctl.take_damaged(&mut buf);
                let _ = port.recv_raw(&mut buf);
            }
        });
        let (_, injected) = ctl.dmg_test(None).unwrap();
        assert!((25..=75).contains(&injected), "{injected}");
        assert_eq!(port.stats().recv + injected, 100);
        assert_eq!(port.stats().recv_errors, 0);
    }

    #[test]
    fn the_share_is_capped_at_100_percent() {
        let (_rig, ctl) = clean_rig(true, 0);
        assert_eq!(ctl.dmg_test(Some(200)), Some((100, 0)));
    }
}

#[test]
fn a_requested_agc_reset_runs_and_returns_to_rx() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        let ctl = port.control();
        ctl.reset_agc();
        until("reset", || fake.count("agc_reset") == 1).await;
        until("rx", || port.is_in_recv_mode()).await;
        ctl.reset_agc();
        until("again", || fake.count("agc_reset") == 2).await;
    });
    assert_eq!(fake.mode(), Mode::Rx);
    let calls = fake.st().calls.clone();
    let at = calls.iter().position(|c| *c == "agc_reset").unwrap();
    assert_eq!(calls[at + 1], "start_rx");
}

#[test]
fn a_requested_agc_reset_is_dropped_while_a_frame_arrives() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.raise(Irq::HEADER_VALID);
        until("latched", || port.is_receiving()).await;
        port.control().reset_agc();
        settle().await;
        assert_eq!(fake.count("agc_reset"), 0);
    });
}

// --- listen-before-talk: reception ends, counters, sends without CAD ---------

/// `(clear, busy, busy_rx, err, gate)`.
fn lbt(port: &RadioPort) -> (u32, u32, u32, u32, u32) {
    let c = port.control().lbt_counters();
    (c.clear, c.busy, c.busy_rx, c.err, c.gate)
}

/// Hands one frame over and waits until the service is done with it, ending it if it got on air.
async fn send_and_finish(fake: &Fake, port: &mut RadioPort, with_lbt: bool) -> Option<TxOutcome> {
    let started = if with_lbt {
        port.start_send_raw(&[1, 2, 3])
    } else {
        port.start_send_raw_no_lbt(&[1, 2, 3])
    };
    started.unwrap();
    for _ in 0..10_000 {
        if fake.mode() == Mode::Tx && fake.st().irq.is_empty() {
            fake.raise(Irq::TX_DONE);
        }
        if !port.is_tx_active() {
            return port.take_send_outcome();
        }
        yield_now().await;
    }
    panic!("the transmit did not end");
}

#[test]
fn every_reception_end_is_stamped_counted_and_wakes() {
    let _c = clock();
    let Rig {
        fake,
        wake,
        service,
        port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        assert_eq!((port.rx_end_seq(), port.last_rx_end_ms()), (0, 0));
        // At clock 0 the stamp reads 1: 0 means "none".
        fake.deliver(&[1; 5], -80, 8);
        until("frame", || port.rx_end_seq() == 1).await;
        assert_eq!(port.last_rx_end_ms(), 1);
        settle().await;
        assert_eq!(wake.take(), RadioEvent::RX);

        let bad = [
            Irq::RX_DONE | Irq::CRC_ERR | Irq::HEADER_VALID,
            Irq::CRC_ERR,
            Irq::HEADER_ERR,
        ];
        for (i, irq) in bad.into_iter().enumerate() {
            advance_ms(100);
            fake.raise(irq);
            let seq = 2 + i as u32;
            until("error", || port.rx_end_seq() == seq).await;
            // The mesh's millisecond clock is the same one.
            assert_eq!(port.last_rx_end_ms(), Instant::now().as_millis() as u32);
            settle().await;
            assert_eq!(wake.take(), RadioEvent::RX, "{irq:?}");
        }

        // A frame starting, an old header error beside it, or a timeout end no reception.
        for irq in [
            Irq::HEADER_VALID,
            Irq::HEADER_VALID | Irq::HEADER_ERR,
            Irq::TIMEOUT,
        ] {
            fake.raise(irq);
            settle().await;
            assert_eq!(port.rx_end_seq(), 4, "{irq:?}");
            assert_eq!(wake.take(), RadioEvent::empty(), "{irq:?}");
        }
    });
}

#[test]
fn a_reception_end_in_duty_cycle_is_noted() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    port.control().set_rx_duty_cycle(true);
    drive(service, async {
        until("cycling", || port.control().rx_duty_cycle_active()).await;
        advance_ms(500);
        fake.deliver(&[1; 5], -80, 8);
        until("frame", || port.stats().recv == 1).await;
        assert_eq!((port.rx_end_seq(), port.last_rx_end_ms()), (1, 500));
        assert_eq!(port.last_rx_start_ms(), 500 - port.est_airtime_ms(5));
        until("re-entered", || fake.count("start_dc") == 2).await;
        advance_ms(500);
        fake.raise(Irq::RX_DONE | Irq::CRC_ERR);
        until("error", || port.rx_end_seq() == 2).await;
        assert_eq!((port.last_rx_start_ms(), port.last_rx_end_ms()), (0, 1000));
        let mut buf = [0u8; MAX_TRANS_UNIT];
        assert!(port.recv_raw(&mut buf).is_some());
    });
}

/// The end of a reception is known before its frame has been read, and its start only afterwards,
/// as part of the same reception.
#[test]
fn a_reception_end_is_known_while_its_frame_is_read() {
    let _c = clock();
    let Rig {
        fake,
        wake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        advance_ms(500);
        fake.st().hold_read = true;
        fake.deliver(&[1; 5], -80, 8);
        until("the end", || port.rx_end_seq() == 1).await;
        advance_ms(7);
        settle().await;
        assert_eq!((port.last_rx_start_ms(), port.last_rx_end_ms()), (0, 500));
        let mut buf = [0u8; MAX_TRANS_UNIT];
        assert!(port.recv_raw(&mut buf).is_none());

        fake.st().hold_read = false;
        until("the frame", || port.stats().recv == 1).await;
        settle().await;
        assert_eq!(port.rx_end_seq(), 1);
        let start = 500 - port.est_airtime_ms(5);
        assert_eq!(
            (port.last_rx_start_ms(), port.last_rx_end_ms()),
            (start, 500)
        );
        assert_eq!(wake.take(), RadioEvent::RX);
        assert!(port.recv_raw(&mut buf).is_some());
    });
}

#[test]
fn lbt_counters_follow_the_verdicts() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| {
        // Host path clear, busy and failed, then the chip-side path clear, busy and failed.
        s.cad = [Ok(false), Ok(true), Err(FakeErr::Bus)].into();
        s.cad_tx = [
            Ok(CadTx::Unsupported),
            Ok(CadTx::Unsupported),
            Ok(CadTx::Unsupported),
            Ok(CadTx::Started),
            Ok(CadTx::Busy),
            Err(FakeErr::Bus),
        ]
        .into();
    });
    // Not ready yet: refused at the port.
    assert_eq!(port.start_send_raw(&[1]), Err(TxStartError::NotReady));
    assert_eq!(lbt(&port), (0, 0, 0, 0, 1));
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        for want in [
            (1, 0, 0, 0, 1),
            (1, 1, 0, 0, 1),
            (1, 1, 0, 1, 1),
            (2, 1, 0, 1, 1),
            (2, 2, 0, 1, 1),
            (2, 2, 0, 2, 1),
        ] {
            let _ = send_and_finish(&fake, &mut port, true).await;
            assert_eq!(lbt(&port), want);
        }
        // A clear channel but no transmission is an error, not a clear.
        fake.st().start_tx_ok = false;
        let out = send_and_finish(&fake, &mut port, true).await;
        assert_eq!(out, Some(TxOutcome::LbtRefused));
        assert_eq!(lbt(&port), (2, 2, 0, 3, 1));
        // The receive gate.
        fake.raise(Irq::HEADER_VALID);
        until("latched", || port.is_receiving()).await;
        let out = send_and_finish(&fake, &mut port, true).await;
        assert_eq!(out, Some(TxOutcome::Gated));
        assert_eq!(lbt(&port), (2, 2, 0, 3, 2));
        port.control().reset_lbt_counters();
        assert_eq!(lbt(&port), (0, 0, 0, 0, 0));
    });
}

#[test]
fn a_send_without_lbt_skips_every_cad_and_is_not_a_clear() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| {
        // Either CAD path would refuse.
        s.cad_tx.push_back(Ok(CadTx::Busy));
        s.cad.push_back(Ok(true));
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        let out = send_and_finish(&fake, &mut port, false).await;
        assert!(matches!(out, Some(TxOutcome::Sent { .. })));
        assert_eq!((fake.count("cad"), fake.count("cad_then_tx")), (0, 0));
        assert_eq!(fake.count("start_tx"), 1);
        assert_eq!(lbt(&port), (0, 0, 0, 0, 0));
        assert_eq!(port.control().cad_status().runs, 0);
        // The next normal send checks the channel again.
        let out = send_and_finish(&fake, &mut port, true).await;
        assert_eq!(out, Some(TxOutcome::LbtRefused));
        assert_eq!(fake.count("cad_then_tx"), 1);
        // A start the chip fails leaves standby and RX is re-entered.
        fake.st().start_tx_ok = false;
        let out = send_and_finish(&fake, &mut port, false).await;
        assert_eq!(out, Some(TxOutcome::LbtRefused));
        assert_eq!(lbt(&port), (0, 1, 0, 1, 0));
        assert!(port.is_in_recv_mode());
    });
}

#[test]
fn a_send_without_lbt_keeps_the_receive_gate() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.raise(Irq::HEADER_VALID);
        until("latched", || port.is_receiving()).await;
        let out = send_and_finish(&fake, &mut port, false).await;
        assert_eq!(out, Some(TxOutcome::Gated));
        assert_eq!(lbt(&port), (0, 0, 0, 0, 1));
    });
    assert_eq!(fake.count("start_tx"), 0);
    assert_eq!(fake.mode(), Mode::Rx);
}

#[test]
fn a_reception_after_a_busy_verdict_counts_once_within_the_window() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.cad = [Ok(true), Ok(true), Ok(true)].into());
    // One full-length packet plus 100 ms.
    let window = u64::from(time_on_air_ms(&modem(8), MAX_TRANS_UNIT)) + 100;
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        for (wait, frames, want) in [(window, 2, 1), (window + 1, 1, 1), (0, 1, 2)] {
            let _ = send_and_finish(&fake, &mut port, true).await;
            advance_ms(wait);
            for _ in 0..frames {
                let seq = port.rx_end_seq();
                fake.deliver(&[1; 5], -80, 8);
                until("frame", || port.rx_end_seq() == seq + 1).await;
                settle().await;
            }
            assert_eq!(lbt(&port).2, want, "after {wait} ms");
        }
    });
}

#[test]
fn cad_symbols_change_the_peak_and_reset_the_statistics() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = rig();
    let ctl = port.control();
    // No CAD base before the first configuration.
    assert!(!ctl.set_lbt_cad_symbols(8));
    assert_eq!(ctl.lbt_cad_symbols(), 0);
    let mut cfg = probe_cfg(0);
    cfg.offset = 3;
    ctl.set_cad_config(cfg);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        assert_eq!(ctl.lbt_cad_symbols(), 4);
        for n in [0, 1, 2, 5, 32, 255] {
            assert!(!ctl.set_lbt_cad_symbols(n), "{n}");
        }
        shared
            .cad
            .lock(|c| c.borrow_mut().ctl.record_probe(0, true));
        assert_eq!(ctl.lbt_slot_ms(), 20);
        assert!(ctl.set_lbt_cad_symbols(16));
        until("reconfigured", || fake.count("configure") == 2).await;
        until("rx", || port.is_in_recv_mode()).await;
        assert_eq!(ctl.lbt_cad_symbols(), 16);
        assert_eq!((ctl.lbt_slot_ms(), port.lbt_slot_ms()), (69, 69));
        // A base for the longer CAD, the same offset, fresh statistics.
        assert_eq!(ctl.cad_offset_base(), (3, 21));
        assert_eq!(level_stats(shared, 0).probes, 0);
        let mut text = std::string::String::new();
        assert!(ctl.format_cad_status(&mut text, 160));
        assert!(text.contains("(b21/16s)"), "{text}");
        let _ = send_and_finish(&fake, &mut port, true).await;
        let p = *fake.st().cad_log.last().unwrap();
        assert_eq!((p.det_peak, p.symbols), (24, 16));
        // From SF9 only 4 symbols fit, whatever is requested.
        ctl.set_modem_config(modem(9));
        until("sf9", || ctl.cad_offset_base().1 == 22).await;
        until("rx", || port.is_in_recv_mode()).await;
        assert_eq!(ctl.lbt_cad_symbols(), 4);
        let _ = send_and_finish(&fake, &mut port, true).await;
        assert_eq!(fake.st().cad_log.last().unwrap().symbols, 4);
    });
}

/// Refused parameters leave the old configuration receiving, with transmit off until a
/// configuration asked for is applied (a `tempradio` return among them).
#[test]
fn a_refused_configuration_blocks_transmit_until_one_is_applied() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.refused_sf = Some(9));
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        port.control().set_modem_config(modem(9));
        until("refused", || fake.count("configure") == 3).await;
        settle().await;
        assert_eq!(port.control().modem_config(), Some(modem(8)));
        assert!(port.is_in_recv_mode());
        assert_eq!(port.start_send_raw(&[1]), Err(TxStartError::Blocked));
        assert_eq!(port.control().tx_blocked(), 1);
        // Re-applying the old configuration by recovery is not what was asked for.
        port.recover_rx_state();
        until("recovered", || fake.count("configure") == 4).await;
        settle().await;
        assert_eq!(port.start_send_raw(&[1]), Err(TxStartError::Blocked));
        port.control().set_modem_config(modem(8));
        until("applied", || fake.count("configure") == 5).await;
        settle().await;
        assert_eq!(port.start_send_raw(&[1]), Ok(()));
    });
}

/// A bus or chip fault is not a refusal: frames wait (they are not dropped) and go out once the
/// configuration asked for is applied, not on the old one.
#[test]
fn a_failed_configuration_holds_transmit_until_it_is_applied() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.st().configure_ok = false;
        port.control().set_modem_config(modem(9));
        until("tried", || fake.count("configure") == 2).await;
        settle().await;
        assert!(!port.is_in_recv_mode());
        assert_eq!(port.start_send_raw(&[1]), Err(TxStartError::NotReady));
        assert_eq!(port.control().tx_blocked(), 0);
        fake.st().configure_ok = true;
        // The retry is due already; a recovery does not jump it.
        port.recover_rx_state();
        settle().await;
        assert_eq!(fake.count("configure"), 2);
        until_advancing("ready again", || port.is_radio_ready()).await;
        assert_eq!(port.start_send_raw(&[1]), Ok(()));
        until("tx", || fake.mode() == Mode::Tx).await;
    });
    assert_eq!(fake.st().tx_cfgs, [modem(9)]);
}

// --- on the air only on the settings asked for ------------------------------

/// `ms` milliseconds of a mesh task that wants to send all the time and now and then asks for a
/// recovery, as the dispatcher does with a radio that is not ready.
async fn hammer(fake: &Fake, port: &mut RadioPort, ms: u32) {
    for i in 0..ms {
        let _ = port.start_send_raw(&[1, 2, 3]);
        if i % 97 == 0 {
            port.recover_rx_state();
        }
        for _ in 0..4 {
            yield_now().await;
        }
        if fake.mode() == Mode::Tx {
            fake.raise(Irq::TX_DONE);
        }
        advance_ms(1);
        yield_now().await;
    }
}

/// Chip faults to survive: one, three, the most tries a refused calibration took on the bench,
/// and for as long as it lasts.
const FAULTS: [u32; 4] = [1, 3, 50, u32::MAX];

/// Sends for a while with a chip that was set to fail `faults` configures, then with a sound one.
/// Everything on the air from the start of this call must be on `want`.
async fn survive(fake: &Fake, port: &mut RadioPort, faults: u32, want: ModemConfig) {
    let (tx, rx, tried) = {
        let st = fake.st();
        (st.tx_cfgs.len(), st.rx_cfgs.len(), st.calls.len())
    };
    if faults == u32::MAX {
        hammer(fake, port, 120_000).await;
        {
            let mut st = fake.st();
            assert_eq!(st.tx_cfgs.len(), tx, "nothing sent");
            assert_eq!(st.rx_cfgs.len(), rx, "nothing received on");
            // Bursts of 3 s, 20 ms between attempts, with pauses from 250 ms doubling to 32 s: the
            // attempts are bounded, whatever the dispatcher asks for.
            let n = st.calls[tried..]
                .iter()
                .filter(|c| **c == "configure")
                .count();
            assert!((800..=1500).contains(&n), "{n} attempts");
            st.configure_faults = 0;
        }
        assert!(!port.control().in_force());
        assert_eq!(port.control().running_config(), None);
        // The CPU may sleep between two attempts.
        assert!(!port.control().is_busy());
        hammer(fake, port, 65_000).await;
    } else {
        hammer(fake, port, 5_000).await;
    }
    assert!(port.control().in_force(), "{faults} faults");
    assert_eq!(port.control().running_config(), Some(want));
    let st = fake.st();
    assert!(st.tx_cfgs.len() > tx, "{faults} faults: sends again");
    assert!(st.tx_cfgs[tx..].iter().all(|c| *c == want));
    assert!(st.rx_cfgs[rx..].iter().all(|c| *c == want));
}

#[test]
fn nothing_is_on_the_air_before_the_first_request() {
    let _c = clock();
    let Rig {
        shared,
        fake,
        service,
        mut port,
        ..
    } = rig();
    // A role that has not asked for anything yet.
    shared.pending_modem.lock(|p| p.set(None));
    drive(service, async {
        hammer(&fake, &mut port, 1_000).await;
        assert_eq!(fake.count("configure"), 0);
        assert_eq!(fake.count("start_rx"), 0);
        assert!(!port.control().in_force());
        assert_eq!(port.control().running_config(), None);
        assert!(!port.control().is_busy(), "the CPU may sleep");
        port.control().set_modem_config(modem(9));
        until("ready", || port.is_radio_ready()).await;
        hammer(&fake, &mut port, 100).await;
    });
    let st = fake.st();
    assert!(!st.tx_cfgs.is_empty());
    assert!(st.tx_cfgs.iter().chain(&st.rx_cfgs).all(|c| *c == modem(9)));
}

#[test]
fn faults_at_boot_never_put_the_radio_on_other_settings() {
    for faults in FAULTS {
        let _c = clock();
        let Rig {
            fake,
            service,
            mut port,
            ..
        } = rig();
        // The stored settings differ from the initial configuration in every field that counts.
        let want = ModemConfig {
            freq_hz: 907_000_000,
            bw_hz: 250_000,
            sf: 10,
            cr: 7,
            tx_power_dbm: 5,
            ..modem(10)
        };
        port.control().set_modem_config(want);
        // Before the service starts: it configures the chip at once.
        fake.st().configure_faults = faults;
        drive(service, survive(&fake, &mut port, faults, want));
        assert!(fake.st().tx_cfgs.iter().all(|c| *c == want));
        assert!(fake.st().rx_cfgs.iter().all(|c| *c == want));
    }
}

#[test]
fn faults_at_a_live_change_never_leave_the_radio_on_the_old_settings() {
    for faults in FAULTS {
        let _c = clock();
        let Rig {
            fake,
            service,
            mut port,
            ..
        } = rig();
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            hammer(&fake, &mut port, 50).await;
            assert!(fake.st().tx_cfgs.contains(&modem(8)));
            // Only the power changes: that is a setting too.
            let want = ModemConfig {
                tx_power_dbm: 3,
                ..modem(8)
            };
            fake.st().configure_faults = faults;
            port.control().set_modem_config(want);
            assert!(!port.control().in_force());
            survive(&fake, &mut port, faults, want).await;
        });
    }
}

#[test]
fn faults_in_recovery_are_retried_on_the_settings_asked_for() {
    for faults in FAULTS {
        let _c = clock();
        let Rig {
            fake,
            service,
            mut port,
            ..
        } = rig();
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            fake.st().configure_faults = faults;
            port.recover_rx_state();
            survive(&fake, &mut port, faults, modem(8)).await;
        });
    }
}

#[test]
fn a_failed_recalibration_is_retried_on_the_settings_asked_for() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| {
        s.image_cal = true;
        s.recal_ok = false;
    });
    drive(service, async {
        until("rx", || port.is_in_recv_mode()).await;
        fake.st().configure_faults = 1;
        port.control().recalibrate();
        until("failed", || fake.count("configure") == 2).await;
        assert!(!port.is_radio_ready());
        survive(&fake, &mut port, 1, modem(8)).await;
    });
}

/// After [`RESET_AFTER`] failed bursts the next one starts with a chip reset, also when the reset itself
/// fails, and the RX gain asked for is set again.
#[test]
fn repeated_faults_reset_the_chip_and_keep_the_rx_gain() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    port.control().set_rx_boosted_gain(false);
    fake.st().configure_ok = false;
    drive(service, async {
        // Three bursts and their pauses: 3.25 s, 3.5 s, 3 s.
        until_advancing("three bursts", || Instant::now().as_millis() > 9_000).await;
        assert_eq!(fake.count("probe"), 1);
        fake.st().probe_ok = false;
        until_advancing("reset", || fake.count("probe") == 3).await;
        let tried = fake.count("configure");
        fake.st().probe_ok = true;
        fake.st().configure_ok = true;
        until_advancing("ready", || port.is_radio_ready()).await;
        assert_eq!(fake.count("configure"), tried + 1);
    });
    assert_eq!(fake.count("probe"), 4);
    assert_eq!(fake.st().boosts, [false, false]);
    assert_eq!(fake.st().rx_cfgs, [modem(8)]);
}

/// Put to sleep for power-off while an attempt is due: at once, and no attempt follows.
#[test]
fn sleep_ends_the_retries() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    fake.st().configure_ok = false;
    drive(service, async {
        hammer(&fake, &mut port, 100).await;
        port.control().sleep();
        until("asleep", || port.control().is_slept()).await;
        let calls = fake.st().calls.len();
        hammer(&fake, &mut port, 10_000).await;
        assert_eq!(fake.st().calls.len(), calls);
    });
}

/// An AGC reset recalibrates the chip: one that fails is followed by a full configuration.
#[test]
fn a_failed_agc_reset_configures_the_chip_afresh() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.agc_ok = false);
    drive(service, async {
        until("rx", || port.is_in_recv_mode()).await;
        fake.st().configure_faults = 2;
        port.control().reset_agc();
        until("failed", || fake.count("configure") == 2).await;
        assert!(!port.is_radio_ready());
        survive(&fake, &mut port, 1, modem(8)).await;
    });
}

/// A new request restarts the quick retries, and the one it replaces is never applied.
#[test]
fn a_new_request_replaces_one_that_is_being_retried() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    fake.st().configure_ok = false;
    drive(service, async {
        for _ in 0..20_000 {
            advance_ms(1);
            yield_now().await;
        }
        fake.st().configure_ok = true;
        assert!(!port.control().in_force());
        port.control().set_modem_config(modem(11));
        until("applied at once", || port.control().in_force()).await;
        hammer(&fake, &mut port, 100).await;
    });
    let st = fake.st();
    assert!(
        st.tx_cfgs
            .iter()
            .chain(&st.rx_cfgs)
            .all(|c| *c == modem(11))
    );
}

/// Stored parameters the chip cannot do: there is no older configuration to receive on.
#[test]
fn refused_parameters_at_boot_keep_the_radio_off_the_air() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.refused_sf = Some(8));
    drive(service, async {
        hammer(&fake, &mut port, 2_000).await;
        assert_eq!(port.start_send_raw(&[1]), Err(TxStartError::Blocked));
        assert!(!port.control().is_busy());
        assert_eq!(port.control().running_config(), None);
    });
    // Not retried: no attempt can succeed.
    assert_eq!(fake.count("configure"), 1);
    assert_eq!(fake.count("start_rx"), 0);
    assert!(fake.st().tx_cfgs.is_empty());
}

/// A configuration asked for while the chip runs its own CAD and transmit: that frame is not cut
/// off and finishes on the settings it started with, the new ones are applied right after, and the
/// next frame uses them.
#[test]
fn a_request_during_the_chips_own_cad_waits_for_that_frame() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.cad_tx.extend([Ok(CadTx::Started), Ok(CadTx::Started)]));
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.st().request_in_cad = Some((port.control(), modem(9)));
        port.start_send_raw(&[1]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        settle().await;
        assert_eq!(fake.mode(), Mode::Tx, "not cut off");
        assert_eq!(fake.count("configure"), 1);
        assert!(!port.control().in_force());
        fake.raise(Irq::TX_DONE);
        until("applied", || port.control().in_force()).await;
        assert!(matches!(
            port.take_send_outcome(),
            Some(TxOutcome::Sent { .. })
        ));
        assert_eq!(fake.count("configure"), 2);
        port.start_send_raw(&[2]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
    });
    assert_eq!(fake.st().tx_cfgs, [modem(8), modem(9)]);
}

/// A frame accepted just before a change the chip fails to take, or refuses, goes back to the
/// queue, with or without a channel check; none runs, and it is not booked as a busy channel.
#[test]
fn an_accepted_frame_is_not_sent_when_the_change_fails() {
    for (refuse, with_lbt) in [(false, true), (true, true), (false, false), (true, false)] {
        let _c = clock();
        let Rig {
            fake,
            service,
            mut port,
            ..
        } = rig();
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            if with_lbt {
                port.start_send_raw(&[1]).unwrap();
            } else {
                port.start_send_raw_no_lbt(&[1]).unwrap();
            }
            if refuse {
                fake.st().refused_sf = Some(9);
            } else {
                fake.st().configure_ok = false;
            }
            port.control().set_modem_config(modem(9));
            until("ended", || !port.is_tx_active()).await;
            assert_eq!(port.take_send_outcome(), Some(TxOutcome::Gated));
            assert_eq!(lbt(&port), (0, 0, 0, 0, 1));
        });
        assert_eq!(fake.count("cad") + fake.count("cad_then_tx"), 0);
        assert_eq!(fake.count("start_tx"), 0);
        assert!(fake.st().tx_cfgs.is_empty());
    }
}

/// A configuration asked for while the listen-before-talk CAD runs: the frame goes back to the
/// queue instead of out on the old one.
#[test]
fn a_request_during_the_cad_stops_the_transmit() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        fake.st().request_in_cad = Some((port.control(), modem(9)));
        port.start_send_raw(&[1]).unwrap();
        until("ended", || !port.is_tx_active()).await;
        assert_eq!(port.take_send_outcome(), Some(TxOutcome::Gated));
        // The CAD found the channel clear, but nothing went out: held, not refused.
        assert_eq!(lbt(&port), (0, 0, 0, 0, 1));
        until("applied", || port.control().in_force()).await;
        port.start_send_raw(&[1]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
    });
    assert_eq!(fake.st().tx_cfgs, [modem(9)]);
}

// --- chip health ------------------------------------------------------------

/// `secs` seconds of a mesh task that drains, maintains and wants to send now and then.
async fn live(fake: &Fake, port: &mut RadioPort, secs: u32) {
    let mut buf = [0u8; MAX_TRANS_UNIT];
    for i in 0..secs * 100 {
        advance_ms(10);
        for _ in 0..4 {
            yield_now().await;
        }
        while port.recv_raw(&mut buf).is_some() {}
        port.maintenance(now_ms());
        if i % 700 == 0 {
            let _ = port.start_send_raw(&[1, 2, 3]);
        }
        if fake.mode() == Mode::Tx {
            fake.raise(Irq::TX_DONE);
        }
        let _ = port.take_send_outcome();
    }
}

/// Continuous and duty-cycled RX.
fn each_mode(test: impl Fn(Rig)) {
    for dc in [false, true] {
        let _c = clock();
        let r = if dc { dc_rig(|_| {}) } else { rig() };
        r.port.control().set_cad_config(probe_cfg(10));
        test(r);
    }
}

#[test]
fn a_chip_that_stops_answering_or_loses_its_settings_is_restarted() {
    for (health, why) in [
        (ChipHealth::NoAnswer, RadioFault::NoAnswer),
        (ChipHealth::Reset, RadioFault::ChipReset),
    ] {
        each_mode(|r| {
            let (fake, mut port) = (r.fake, r.port);
            port.control().set_rx_boosted_gain(false);
            drive(r.service, async {
                live(&fake, &mut port, 60).await;
                assert_eq!(port.control().restarts(), (0, RadioFault::None));
                let floor = port.noise_floor();
                fake.st().health = health;
                // A sample is due within 15 s; the next two follow 5 s and 25 s after it.
                live(&fake, &mut port, 41).await;
                assert_eq!(port.control().restarts(), (1, why));
                assert!(port.control().in_force() && port.is_in_recv_mode());
                assert!(port.noise_floor() <= floor, "no garbage in the floor");
                live(&fake, &mut port, 120).await;
                assert_eq!(port.control().restarts(), (1, why));
            });
            assert_eq!(fake.st().boosts, [false, false], "the RX gain is kept");
            assert!(fake.st().rx_cfgs.iter().all(|c| *c == modem(8)));
        });
    }
}

#[test]
fn one_or_two_bad_checks_are_forgiven() {
    each_mode(|r| {
        let (fake, mut port) = (r.fake, r.port);
        drive(r.service, async {
            for _ in 0..20 {
                live(&fake, &mut port, 20).await;
                let checks = fake.count("check");
                fake.st().health = ChipHealth::NoAnswer;
                while fake.count("check") < checks + 2 {
                    live(&fake, &mut port, 1).await;
                }
                fake.st().health = ChipHealth::Good;
            }
            live(&fake, &mut port, 20).await;
            assert_eq!(port.control().restarts().0, 0);
        });
        assert_eq!(fake.count("probe"), 1);
    });
}

/// The check in continuous RX during a floor sample sees more than one in duty cycle: what it found
/// must outlast the return to duty cycle, however few samples there were before a settings change.
#[test]
fn a_doubt_from_a_floor_sample_survives_the_return_to_duty_cycle() {
    for samples in [1, 2] {
        let _c = clock();
        let r = dc_rig(|_| {});
        r.port.control().set_cad_config(probe_cfg(0));
        let (fake, mut port) = (r.fake, r.port);
        drive(r.service, async {
            live(&fake, &mut port, 20).await;
            fake.st().left_rx = true;
            for _ in 0..samples {
                let checks = fake.count("check");
                while fake.count("check") == checks {
                    live(&fake, &mut port, 1).await;
                }
            }
            port.control().set_modem_config(modem(9));
            live(&fake, &mut port, 1).await;
            assert_eq!(port.control().restarts(), (1, RadioFault::ChipReset));
            assert!(port.control().in_force() && port.is_in_recv_mode());
        });
        assert!(!fake.st().left_rx, "brought up again");
    }
}

#[test]
fn a_chip_may_need_several_restarts() {
    each_mode(|r| {
        let (fake, mut port) = (r.fake, r.port);
        drive(r.service, async {
            live(&fake, &mut port, 20).await;
            fake.st().health = ChipHealth::NoAnswer;
            fake.st().probe_faults = 4;
            live(&fake, &mut port, 60).await;
            assert_eq!(port.control().restarts(), (5, RadioFault::NoAnswer));
            assert!(port.control().in_force() && port.is_in_recv_mode());
            let sent = fake.st().tx_cfgs.len();
            live(&fake, &mut port, 20).await;
            assert!(fake.st().tx_cfgs.len() > sent, "sends again");
        });
    });
}

#[test]
fn a_dead_chip_is_retried_for_ever_at_growing_pauses_without_transmitting() {
    each_mode(|r| {
        let (fake, mut port) = (r.fake, r.port);
        drive(r.service, async {
            live(&fake, &mut port, 20).await;
            fake.st().health = ChipHealth::NoAnswer;
            fake.st().probe_ok = false;
            live(&fake, &mut port, 40).await;
            let sent = fake.st().tx_cfgs.len();
            let calls = fake.st().calls.len();
            live(&fake, &mut port, 600).await;
            assert_eq!(fake.st().tx_cfgs.len(), sent, "nothing sent");
            assert_eq!(port.start_send_raw(&[1]), Err(TxStartError::NotReady));
            assert!(!port.control().in_force());
            assert_eq!(port.control().running_config(), None);
            assert!(!port.is_in_recv_mode());
            assert!(!port.control().is_busy(), "the CPU may sleep");
            // One probe per 32 s and nothing else.
            let n = fake.st().calls.len() - calls;
            assert!((15..=22).contains(&n), "{n} calls");
        });
        let st = fake.st();
        let gaps: Vec<u64> = st.probed_at[1..]
            .windows(2)
            .map(|w| (w[1] - w[0]) / 10 * 10)
            .collect();
        assert_eq!(
            gaps[..9],
            [250, 500, 1000, 2000, 4000, 8000, 16000, 32000, 32000]
        );
    });
}

#[test]
fn a_dead_chip_at_boot_is_retried_until_it_answers() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.probe_ok = false);
    drive(service, async {
        live(&fake, &mut port, 120).await;
        assert!(!port.is_radio_ready());
        assert!(!port.control().is_busy(), "the CPU may sleep");
        assert_eq!(port.control().restarts().1, RadioFault::NoAnswer);
        assert_eq!(fake.count("configure"), 0);
        fake.st().probe_ok = true;
        live(&fake, &mut port, 33).await;
        assert!(port.control().in_force() && port.is_in_recv_mode());
    });
    assert_eq!(fake.st().configured, Some(modem(8)));
}

/// Passes every bring-up and fails every check: the restarts must not follow each other as fast as
/// the checks allow.
#[test]
fn a_chip_that_relapses_is_restarted_at_growing_pauses() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| {
        s.incurable = true;
        s.health = ChipHealth::NoAnswer;
    });
    drive(service, live(&fake, &mut port, 900));
    let st = fake.st();
    let gaps: Vec<u64> = st.probed_at[2..].windows(2).map(|w| w[1] - w[0]).collect();
    assert!(gaps.len() > 10);
    assert!(gaps.iter().all(|g| *g >= 10_000), "{gaps:?}");
    assert!(gaps[gaps.len() - 1] >= gaps[0] + 25_000, "{gaps:?}");
}

/// Its restarts work: a node that keeps it waiting only stays deaf for longer.
#[test]
fn a_chip_that_keeps_resetting_itself_is_back_within_a_second() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig();
    drive(service, async {
        live(&fake, &mut port, 5).await;
        let mut pauses = Vec::new();
        for i in 0..12 {
            fake.st().health = ChipHealth::Reset;
            let failed = Instant::now().as_millis();
            port.start_send_raw(&[1, 2, 3]).unwrap();
            // The first check after the failed channel check finds it.
            fake.st().cad.push_back(Err(FakeErr::Reset));
            until_advancing("restart", || port.control().restarts().0 == i + 1).await;
            until_advancing("receive", || port.is_in_recv_mode()).await;
            pauses.push((Instant::now().as_millis() - failed) / 50 * 50);
            let _ = port.take_send_outcome();
            live(&fake, &mut port, 3).await;
        }
        assert_eq!(port.control().restarts().1, RadioFault::ChipReset);
        // It sends in between, so its restarts are worth it.
        assert_eq!(pauses[..4], [0, 250, 500, 1000]);
        assert!(pauses[4..].iter().all(|p| *p == 1000), "{pauses:?}");
        // One that then no longer answers waits longer from there on.
        fake.st().incurable = true;
        fake.st().health = ChipHealth::NoAnswer;
        live(&fake, &mut port, 300).await;
        let st = fake.st();
        let last: Vec<u64> = st.probed_at[st.probed_at.len() - 3..]
            .windows(2)
            .map(|w| w[1] - w[0])
            .collect();
        assert!(last.iter().all(|g| *g > 20_000), "{last:?}");
    });
}

/// How long the radio is off the air when it is restarted next, ms. `each` runs every 10 ms until
/// then. Nothing is sent or received.
async fn outage(port: &mut RadioPort, mut each: impl FnMut(&mut RadioPort)) -> u64 {
    let restarts = port.control().restarts().0;
    for _ in 0..12_000 {
        // The first one is over at once.
        if !port.is_radio_ready() || port.control().restarts().0 != restarts {
            break;
        }
        advance_ms(10);
        settle().await;
        each(port);
        settle().await;
    }
    let down = Instant::now();
    while !port.is_in_recv_mode() || !port.is_radio_ready() {
        advance_ms(10);
        settle().await;
    }
    assert_eq!(port.control().restarts().0, restarts + 1);
    down.elapsed().as_millis() / 50 * 50
}

/// A supply that breaks down at every transmit, or a chip that cannot send: the restarts must not go
/// on once a second for ever. A frame sent or received makes them worth it again.
#[test]
fn restarts_without_a_frame_in_between_become_rare() {
    for (error, fault) in [
        (FakeErr::Reset, RadioFault::ChipReset),
        (FakeErr::Bus, RadioFault::Transmit),
    ] {
        for received in [false, true] {
            let _c = clock();
            let r = rig();
            let (fake, mut port) = (r.fake, r.port);
            drive(r.service, async {
                until("rx", || port.is_in_recv_mode()).await;
                let send = |port: &mut RadioPort| {
                    if port.take_send_outcome().is_some() || !port.is_tx_active() {
                        fake.st().cad = [Err(error)].into();
                        let _ = port.start_send_raw(&[1, 2, 3]);
                    }
                };
                let mut pauses = Vec::new();
                for _ in 0..11 {
                    pauses.push(outage(&mut port, send).await);
                }
                assert_eq!(port.control().restarts().1, fault);
                assert_eq!(
                    pauses,
                    [
                        0, 250, 500, 1000, 1000, 2000, 4000, 8000, 16_000, 32_000, 32_000
                    ],
                    "{fault:?}"
                );
                let _ = port.take_send_outcome();
                if received {
                    fake.deliver(&[1, 2, 3], -90, 20);
                    settle().await;
                } else {
                    fake.st().cad.clear();
                    port.start_send_raw(&[1, 2, 3]).unwrap();
                    until("tx", || fake.mode() == Mode::Tx).await;
                    fake.raise(Irq::TX_DONE);
                    until("tx end", || !port.is_tx_active()).await;
                }
                assert_eq!(outage(&mut port, send).await, 1000);
            });
        }
    }
}

/// Its receiver works, so it must not be kept waiting longer than a chip that was reset.
#[test]
fn a_restart_for_failed_probes_comes_within_a_second() {
    let _c = clock();
    let r = rig();
    r.port.control().set_cad_config(probe_cfg(10));
    let (fake, mut port) = (r.fake, r.port);
    drive(r.service, async {
        until("rx", || port.is_in_recv_mode()).await;
        for _ in 0..4 {
            outage(&mut port, |port| {
                fake.st().cad = [Err(FakeErr::Reset)].into();
                let _ = port.start_send_raw(&[1, 2, 3]);
            })
            .await;
        }
        let _ = port.take_send_outcome();
        fake.st().probe = std::iter::repeat_n(Err(FakeErr::Bus), 3).collect();
        let pause = outage(&mut port, |port| port.maintenance(now_ms())).await;
        assert_eq!(port.control().restarts().1, RadioFault::Cad);
        assert_eq!(pause, 1000);
    });
}

/// It says so itself, so nothing has to fail twice more first.
#[test]
fn one_receiver_start_that_finds_the_chip_reset_restarts_it() {
    let _c = clock();
    let r = rig();
    let (fake, mut port) = (r.fake, r.port);
    drive(r.service, async {
        until("rx", || port.is_in_recv_mode()).await;
        fake.st().start_rx_reset = true;
        port.recover_rx_state();
        settle().await;
        assert_eq!(port.control().restarts(), (1, RadioFault::ChipReset));
        assert!(port.is_in_recv_mode());
    });
}

/// TX_DONE never comes, and the chip lost its settings on the air. It would take the RX entry behind
/// a failed transmit, but hear nothing.
#[test]
fn a_transmit_lost_on_the_air_has_the_chip_checked_before_rx() {
    each_mode(|r| {
        let (fake, mut port) = (r.fake, r.port);
        drive(r.service, async {
            until("ready", || port.is_radio_ready()).await;
            port.start_send_raw_no_lbt(&[1, 2, 3]).unwrap();
            until("tx", || fake.mode() == Mode::Tx).await;
            let entries = || {
                let st = fake.st();
                st.rx_cfgs.len() + st.dc_windows.len()
            };
            let before = entries();
            fake.st().health = ChipHealth::Reset;
            advance_ms(u64::from(tx_wait_budget_ms(&modem(8), 3)));
            until("tx end", || !port.is_tx_active()).await;
            assert_eq!(port.take_send_outcome(), Some(TxOutcome::Failed));
            assert_eq!(entries(), before);
            until_advancing("restart", || port.is_in_recv_mode()).await;
            assert_eq!(port.control().restarts(), (1, RadioFault::ChipReset));
        });
    });
}

/// Every check passes. Failures before and after the start of the transmit count alike, and only a
/// frame that was sent clears them: one received or new settings say nothing about them.
#[test]
fn three_failed_transmits_in_a_row_restart_a_chip_that_looks_sound() {
    each_mode(|r| {
        let (fake, mut port) = (r.fake, r.port);
        // With passed checks at the samples in between.
        async fn fail(fake: &Fake, port: &mut RadioPort, on_air: bool) {
            until_advancing("ready", || port.is_radio_ready() && port.is_in_recv_mode()).await;
            fake.st().start_tx_ok = on_air;
            port.start_send_raw_no_lbt(&[1, 2, 3]).unwrap();
            if on_air {
                until_advancing("tx", || fake.mode() == Mode::Tx).await;
                fake.raise(Irq::TIMEOUT);
            }
            until_advancing("tx end", || !port.is_tx_active()).await;
            fake.st().start_tx_ok = true;
            let _ = port.take_send_outcome();
            for _ in 0..200 {
                advance_ms(100);
                settle().await;
                port.maintenance(now_ms());
            }
        }
        drive(r.service, async {
            fail(&fake, &mut port, true).await;
            fail(&fake, &mut port, false).await;
            port.start_send_raw_no_lbt(&[1, 2, 3]).unwrap();
            until_advancing("tx", || fake.mode() == Mode::Tx).await;
            fake.raise(Irq::TX_DONE);
            until_advancing("tx end", || !port.is_tx_active()).await;
            let _ = port.take_send_outcome();
            // The restart starts the count again too.
            for restarts in 1..=2 {
                for on_air in [false, true, false] {
                    assert_eq!(port.control().restarts().0, restarts - 1);
                    fake.deliver(&[1, 2, 3], -90, 20);
                    settle().await;
                    port.recover_rx_state();
                    settle().await;
                    fail(&fake, &mut port, on_air).await;
                }
                assert_eq!(port.control().restarts(), (restarts, RadioFault::Transmit));
            }
            assert!(port.control().in_force() && port.is_in_recv_mode());
        });
    });
}

/// Each start fails without an answer, each check right behind it passes, and the frame goes back to
/// the queue. On a busy channel frames come in all the time.
#[test]
fn a_frame_that_never_starts_is_not_held_for_ever() {
    each_mode(|r| {
        let (fake, mut port) = (r.fake, r.port);
        drive(r.service, async {
            until("rx", || port.is_in_recv_mode()).await;
            let mut buf = [0u8; MAX_TRANS_UNIT];
            for _ in 0..3 {
                assert_eq!(port.control().restarts().0, 0);
                fake.st().cad = [Err(FakeErr::NoAnswer)].into();
                port.start_send_raw(&[1, 2, 3]).unwrap();
                until_advancing("tx end", || !port.is_tx_active()).await;
                assert_eq!(port.take_send_outcome(), Some(TxOutcome::Gated));
                fake.deliver(&[4, 5, 6], -90, 20);
                settle().await;
                assert!(port.control().restarts().0 > 0 || port.recv_raw(&mut buf).is_some());
            }
            until_advancing("restart", || port.is_in_recv_mode()).await;
            assert_eq!(port.control().restarts(), (1, RadioFault::Transmit));
            port.start_send_raw(&[1, 2, 3]).unwrap();
            until_advancing("tx", || fake.mode() == Mode::Tx).await;
        });
    });
}

/// A chip that does not answer or was reset says nothing about the channel, so the dispatcher must
/// not make the channel check less sensitive for it.
#[test]
fn a_failed_channel_check_of_a_chip_in_doubt_is_no_busy_channel() {
    for (error, health, want) in [
        (FakeErr::Bus, ChipHealth::Good, TxOutcome::LbtRefused),
        (FakeErr::Bus, ChipHealth::NoAnswer, TxOutcome::Gated),
        (FakeErr::Bus, ChipHealth::Reset, TxOutcome::Gated),
        (FakeErr::NoAnswer, ChipHealth::Good, TxOutcome::Gated),
        (FakeErr::Reset, ChipHealth::Good, TxOutcome::Gated),
    ] {
        let _c = clock();
        let Rig {
            fake,
            service,
            mut port,
            ..
        } = rig();
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            fake.st().cad.push_back(Err(error));
            fake.st().health = health;
            port.start_send_raw(&[1, 2, 3]).unwrap();
            until("tx end", || !port.is_tx_active()).await;
            assert_eq!(
                port.take_send_outcome(),
                Some(want),
                "{error:?}, {health:?}"
            );
            assert_eq!(port.control().cad_status().errors, 1);
        });
    }
}

/// The receiver works: more restarts would only cost frames. New settings are worth a new try, but
/// no restart; a probe that works makes everything as before.
#[test]
fn probes_that_keep_failing_on_a_sound_chip_restart_it_once_and_then_end() {
    let failing_probes = |r: Rig| {
        let (fake, mut port) = (r.fake, r.port);
        let bad = |n| fake.st().probe = std::iter::repeat_n(Err(FakeErr::Bus), n).collect();
        drive(r.service, async {
            bad(1000);
            live(&fake, &mut port, 1800).await;
            assert_eq!(port.control().restarts(), (1, RadioFault::Cad));
            assert_eq!(fake.count("cad_probe"), 6);
            assert!(port.is_in_recv_mode());
            port.control().set_modem_config(modem(9));
            live(&fake, &mut port, 600).await;
            assert_eq!(port.control().restarts().0, 1);
            assert_eq!(fake.count("cad_probe"), 9);
            bad(0);
            port.control().set_modem_config(modem(8));
            live(&fake, &mut port, 60).await;
            assert!(fake.count("cad_probe") > 10);
            bad(3);
            live(&fake, &mut port, 120).await;
            assert_eq!(port.control().restarts().0, 2);
        });
    };
    each_mode(|r| {
        // The probes end twice: after the restart, and after the new settings.
        let lines = crate::test_log::count("probes keep failing", || failing_probes(r));
        assert_eq!(lines, 2);
    });
}

#[test]
fn three_failed_probes_in_a_row_restart_the_chip() {
    each_mode(|r| {
        let (fake, mut port) = (r.fake, r.port);
        drive(r.service, async {
            let bad = || Err(FakeErr::Bus);
            fake.st().probe.extend([
                bad(),
                bad(),
                Ok(CadProbe::Free),
                bad(),
                bad(),
                Ok(CadProbe::Free),
            ]);
            live(&fake, &mut port, 120).await;
            assert!(fake.st().probe.is_empty());
            assert_eq!(port.control().restarts().0, 0);
            fake.st().probe.extend([bad(), bad(), bad()]);
            live(&fake, &mut port, 60).await;
            assert_eq!(port.control().restarts(), (1, RadioFault::Cad));
            assert!(port.control().in_force());
        });
    });
}

#[test]
fn one_probe_that_finds_the_chip_reset_restarts_it() {
    each_mode(|r| {
        let (fake, mut port) = (r.fake, r.port);
        drive(r.service, async {
            live(&fake, &mut port, 20).await;
            fake.st().probe.push_back(Err(FakeErr::Reset));
            live(&fake, &mut port, 40).await;
            assert!(fake.st().probe.is_empty());
            assert_eq!(port.control().restarts(), (1, RadioFault::ChipReset));
            assert!(port.control().in_force() && port.is_in_recv_mode());
        });
    });
}

#[test]
fn events_without_an_irq_restart_only_a_chip_that_fails_its_check() {
    for (health, restarts) in [(ChipHealth::Good, 0), (ChipHealth::NoAnswer, 1)] {
        each_mode(|r| {
            let (fake, mut port) = (r.fake, r.port);
            drive(r.service, async {
                live(&fake, &mut port, 2).await;
                // Three to doubt the chip, and three failed checks from the third on.
                for i in 0..5 {
                    // A sample adds its own failed check before the last one.
                    assert!(i == 4 || port.control().restarts().0 == 0, "event {i}");
                    if i == 2 {
                        fake.st().health = health;
                    }
                    fake.st().empty_reads = 1;
                    fake.raise(Irq::RX_DONE);
                    live(&fake, &mut port, 1).await;
                }
                assert_eq!(port.control().restarts().0, restarts);
                assert!(port.is_in_recv_mode());
            });
        });
    }
}

/// A glitch while the check after three empty reads runs.
#[test]
fn one_failed_check_among_empty_reads_restarts_nothing() {
    each_mode(|r| {
        let (fake, mut port) = (r.fake, r.port);
        drive(r.service, async {
            live(&fake, &mut port, 2).await;
            for i in 0..9 {
                let bad = i % 3 == 2;
                fake.st().health = if bad {
                    ChipHealth::NoAnswer
                } else {
                    ChipHealth::Good
                };
                fake.st().empty_reads = 1;
                fake.raise(Irq::RX_DONE);
                // Apart, so that DIO1 is not taken for stuck.
                advance_ms(60);
                settle().await;
                let mut buf = [0u8; MAX_TRANS_UNIT];
                while port.recv_raw(&mut buf).is_some() {}
                settle().await;
            }
            assert!(fake.count("check") >= 4);
            fake.st().health = ChipHealth::Good;
            live(&fake, &mut port, 60).await;
            assert_eq!(port.control().restarts().0, 0);
        });
    });
}

/// DIO1 stuck high on a bus that works: a sound chip, so nothing restarts it, but the receiver must
/// not be started again without end. The pauses grow to 1 s, a request ends one early, and an event
/// that can be read ends them.
#[test]
fn a_stuck_dio1_in_duty_cycle_is_waited_out() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|_| {});
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        // Limited, so that a service that never waits ends here too.
        fake.st().empty_reads = 1_000;
        fake.st().dio1_high = true;
        let start = Instant::now();
        let mut at = Vec::new();
        for _ in 0..4_000 {
            advance_ms(1);
            settle().await;
            let n = fake.count("start_dc") - 1;
            at.resize(n, (Instant::now() - start).as_millis());
        }
        assert_eq!(at.len(), 7, "{at:?}");
        let gaps: Vec<u64> = at.windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(gaps[1..], [250, 500, 1_000, 1_000, 1_000], "{at:?}");
        assert_eq!(port.control().restarts().0, 0);
        // A request does not wait for the pause to end.
        port.control().set_rx_boosted_gain(true);
        settle().await;
        assert_eq!(fake.count("set_rx_boosted"), 1);
        // DIO1 works again: the next empty read is one of its own.
        fake.st().empty_reads = 0;
        fake.st().dio1_high = false;
        advance_ms(1_000);
        settle().await;
        fake.deliver(&[1, 2, 3], -80, 20);
        settle().await;
        assert!(port.recv_raw(&mut [0u8; MAX_TRANS_UNIT]).is_some());
        let starts = fake.count("start_dc");
        fake.st().empty_reads = 1;
        fake.raise(Irq::RX_DONE);
        settle().await;
        assert_eq!(fake.count("start_dc"), starts + 1);
    });
}

/// Empty reads that come now and then are no stuck DIO1: the receiver is back at once each time.
#[test]
fn empty_reads_far_apart_are_not_waited_for() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = dc_rig(|_| {});
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        for i in 0..10 {
            advance_ms(100);
            settle().await;
            let starts = fake.count("start_dc");
            fake.st().empty_reads = 1;
            fake.raise(Irq::RX_DONE);
            settle().await;
            assert_eq!(fake.count("start_dc"), starts + 1, "read {i}");
        }
    });
}

/// A gain change the chip may not have taken has RX started again, which writes it.
#[test]
fn a_gain_change_that_fails_starts_rx_again() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    drive(service, async {
        until("rx", || fake.mode() == Mode::Rx).await;
        for (ok, starts) in [(true, 1), (false, 2)] {
            fake.st().boost_ok = ok;
            port.control().set_rx_boosted_gain(true);
            settle().await;
            assert_eq!(fake.count("start_rx"), starts);
        }
        assert!(port.is_in_recv_mode());
    });
}

/// The sleep in a recalibration hides a reset from every check after it: what the driver saw then
/// has the chip restarted.
#[test]
fn a_recalibration_that_finds_a_reset_restarts_the_chip() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig_with(|s| s.image_cal = true);
    drive(service, async {
        until("rx", || fake.mode() == Mode::Rx).await;
        fake.st().recal_reset = true;
        port.control().recalibrate();
        settle().await;
        assert_eq!(port.control().restarts(), (1, RadioFault::ChipReset));
        assert!(port.is_in_recv_mode() && port.control().in_force());
        // Any other failure only has it configured again.
        fake.st().recal_ok = false;
        port.control().recalibrate();
        settle().await;
        assert_eq!(port.control().restarts().0, 1);
        assert!(port.is_in_recv_mode());
    });
}

/// The receive behind a busy calibration probe ends by itself, and the chip is in standby then: a
/// check would take a sound chip for one that was reset.
#[test]
fn the_end_of_a_probe_is_no_moment_for_a_check() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = probe_rig(|s| s.probe.push_back(Ok(CadProbe::Busy)));
    drive(service, async {
        until("rx", || fake.mode() == Mode::Rx).await;
        advance_ms(1_000);
        port.maintenance(NOISE_FLOOR_INTERVAL_MS);
        until_advancing("probe", || fake.count("cad_probe") == 1).await;
        // The sample's own check has started the count again.
        let checks = fake.count("check");
        for _ in 1..EVENTS_PER_CHECK {
            fake.raise(Irq::HEADER_VALID);
            settle().await;
        }
        fake.st().health = ChipHealth::Reset;
        fake.raise(Irq::TIMEOUT);
        settle().await;
        assert_eq!(fake.count("check"), checks);
        // In RX again: the next event has it.
        fake.st().health = ChipHealth::Good;
        fake.raise(Irq::HEADER_VALID);
        settle().await;
        assert_eq!(fake.count("check"), checks + 1);
    });
}

/// The samples space the restarts by themselves, whether or not each counts as a relapse.
#[test]
fn a_relapsing_chip_is_not_restarted_in_quick_succession_at_the_longest_interval() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| {
        s.incurable = true;
        s.health = ChipHealth::Reset;
    });
    port.control().set_cad_config(probe_cfg(255));
    drive(service, live(&fake, &mut port, 8_000));
    let st = fake.st();
    let gaps: Vec<u64> = st.probed_at[2..].windows(2).map(|w| w[1] - w[0]).collect();
    assert!(gaps.len() > 10);
    assert!(gaps.iter().all(|g| *g >= 255_000), "{gaps:?}");
}

#[test]
fn a_chip_that_cannot_start_rx_is_restarted() {
    each_mode(|r| {
        let (fake, mut port) = (r.fake, r.port);
        drive(r.service, async {
            live(&fake, &mut port, 2).await;
            fake.st().start_rx_ok = false;
            port.recover_rx_state();
            live(&fake, &mut port, 300).await;
            let (n, why) = port.control().restarts();
            assert_eq!(why, RadioFault::RxStart);
            // Paced, although every restart fails within milliseconds.
            assert!((8..=20).contains(&n), "{n}");
            fake.st().start_rx_ok = true;
            live(&fake, &mut port, 33).await;
            assert!(port.is_in_recv_mode());
        });
    });
}

/// Two hours of ordinary life: frames, bad frames, signals during the samples, CAD errors now and
/// then, empty reads, transmits, settings changes. No restart.
#[test]
fn a_healthy_chip_is_never_restarted() {
    each_mode(|r| {
        let (fake, mut port) = (r.fake, r.port);
        drive(r.service, async {
            for i in 0..720u32 {
                live(&fake, &mut port, 10).await;
                match i % 9 {
                    0 | 4 => fake.deliver(&[7; 12], -80, 20),
                    1 => fake.raise(Irq::CRC_ERR),
                    2 => fake.st().polled |= Irq::PREAMBLE_DETECTED,
                    3 => fake.st().probe.push_back(Err(FakeErr::Bus)),
                    5 => {
                        fake.st().empty_reads = 1;
                        fake.raise(Irq::RX_DONE);
                    }
                    6 => port.recover_rx_state(),
                    7 => fake.st().probe.push_back(Ok(CadProbe::Busy)),
                    _ => port.control().set_modem_config(modem(7 + (i % 5) as u8)),
                }
            }
            live(&fake, &mut port, 10).await;
            assert_eq!(port.control().restarts(), (0, RadioFault::None));
            assert!(port.control().in_force());
        });
        assert_eq!(fake.count("probe"), 1);
        assert!(fake.count("check") > 200);
    });
}

/// DIO1 stuck high while a frame goes out, with an IRQ to read or without: the wait for its end is
/// over at once, not at the deadline, which a transmit that always has an event to serve would never
/// look at.
#[test]
fn events_without_end_do_not_hold_a_transmit() {
    for dead in [false, true] {
        each_mode(|r| {
            let (fake, mut port) = (r.fake, r.port);
            drive(r.service, async {
                until("rx", || port.is_in_recv_mode()).await;
                port.start_send_raw(&[1, 2, 3]).unwrap();
                until("tx", || fake.mode() == Mode::Tx).await;
                if dead {
                    fake.st().empty_reads = u32::MAX;
                    fake.st().dio1_high = true;
                } else {
                    fake.st().stuck = Irq::HEADER_ERR;
                }
                until("the end", || fake.mode() != Mode::Tx).await;
                settle().await;
                assert_eq!(port.take_send_outcome(), Some(TxOutcome::Failed));
            });
        });
    }
}

/// DIO1 has not fallen yet when the wait for the end of a frame begins, so there is nothing to read:
/// a standby now would cut the frame off.
#[test]
fn an_empty_read_does_not_end_a_transmit() {
    each_mode(|r| {
        let (fake, mut port) = (r.fake, r.port);
        drive(r.service, async {
            until("rx", || port.is_in_recv_mode()).await;
            port.start_send_raw(&[1, 2, 3]).unwrap();
            until("tx", || fake.mode() == Mode::Tx).await;
            fake.st().empty_reads = TX_STRAY_EVENTS.into();
            fake.st().dio1_high = true;
            until("the reads", || fake.st().empty_reads == 0).await;
            settle().await;
            assert_eq!(fake.mode(), Mode::Tx);
            fake.raise(Irq::TX_DONE);
            until("tx end", || !port.is_tx_active()).await;
            assert!(matches!(
                port.take_send_outcome(),
                Some(TxOutcome::Sent { .. })
            ));
        });
    });
}

// --- the dispatcher over a radio that is off its settings -------------------

/// The dispatcher's clock, the service's own.
struct MeshClock;

impl MillisClock for MeshClock {
    fn millis(&self) -> u32 {
        Instant::now().as_millis() as u32
    }
}

struct NoRtc;

impl RtcClock for NoRtc {
    fn now(&self) -> u32 {
        0
    }
    fn set(&mut self, _t: u32, _src: TimeSource) -> Result<(), ClockError> {
        Ok(())
    }
}

struct LowRng;

impl Rng for LowRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        dest.fill(0);
    }
}

const MAX_WAIT_MS: u32 = 30 * 60 * 1000;
const RESERVE: u8 = 8;

/// The roles' dispatcher policy; every received packet is forwarded.
#[derive(Default)]
struct Forwarder {
    /// First payload bytes of the packets given up on.
    lost: Vec<u8>,
    starved: u32,
}

impl DispatchHandler for Forwarder {
    fn rx_delay_ms(&self, _score: f32, _airtime_ms: u32) -> u32 {
        0
    }
    fn cad_fail_retry_delay_ms(&self, _rng: &mut dyn Rng, slot_ms: u32) -> u32 {
        slot_ms.max(20)
    }
    fn lbt_ceiling_ms(&self) -> u32 {
        15_000
    }
    fn lbt_refusal(&self) -> LbtRefusal {
        LbtRefusal::Requeue
    }
    fn tx_starvation_ms(&self) -> Option<u32> {
        Some(60_000)
    }
    fn on_tx_starvation(&mut self, _streak_ms: u32) {
        self.starved += 1;
    }
    fn forward_limits(&self, _pool: usize) -> ForwardLimits {
        ForwardLimits {
            max_wait_ms: MAX_WAIT_MS,
            reserve: RESERVE,
        }
    }
    fn on_recv(&mut self, _io: &mut DispatchIo<'_>, _pkt: &mut Packet) -> RecvAction {
        RecvAction::Retransmit {
            priority: 1,
            delay_ms: 1_000,
        }
    }
    fn log_tx_fail(&mut self, p: &Packet, _len: usize) {
        self.lost.push(p.payload[0]);
    }
    fn log_tx_requeued(&mut self, _p: &Packet, _len: usize) {}
}

/// A mesh node on the service's port, with frames of one payload byte.
struct Node {
    d: Dispatcher<RadioPort>,
    h: Forwarder,
}

const FORWARD: u8 = 0xF0;
const OWN: u8 = 0x0E;

impl Node {
    fn new(port: RadioPort) -> Self {
        Self {
            d: Dispatcher::new(port, 0),
            h: Forwarder::default(),
        }
    }

    /// Polls the dispatcher every `every` ms for `ms`, ending each transmit that got on air.
    async fn run(&mut self, fake: &Fake, ms: u32, every: u32) {
        for _ in 0..ms / every {
            let mut env = Env {
                ms: &MeshClock,
                rtc: &mut NoRtc,
                rng: &mut LowRng,
            };
            self.d.poll(&mut self.h, &mut env);
            for _ in 0..4 {
                yield_now().await;
            }
            if fake.mode() == Mode::Tx {
                fake.raise(Irq::TX_DONE);
            }
            advance_ms(u64::from(every));
            for _ in 0..4 {
                yield_now().await;
            }
        }
    }

    fn queue_own(&mut self) {
        let h = self.d.obtain_new_packet().expect("a free packet");
        assert!(try_parse_packet(self.d.packet_mut(&h), &[9, 0, OWN]));
        self.d.send_packet(h, 0, 1_000, MeshClock.millis());
    }

    /// Both kinds of packet queued, due in a second, on a radio in order.
    async fn queue_both(&mut self, fake: &Fake) {
        until("ready", || self.d.radio().is_radio_ready()).await;
        fake.deliver(&[9, 0, FORWARD], -80, 8);
        self.run(fake, 100, 10).await;
        self.queue_own();
        assert_eq!(self.d.pool().outbound_total(), 2);
    }

    /// Nothing of this was a busy channel.
    fn assert_no_refusal(&self) {
        let s = self.d.lbt_stats(MeshClock.millis());
        assert_eq!((s.streak_ms, s.max_ms, s.refusals), (0, 0, 0));
        assert_eq!(self.h.starved, 0);
        let c = self.d.radio().control().lbt_counters();
        assert_eq!((c.busy, c.busy_rx, c.err), (0, 0, 0));
    }
}

/// The chip fails to take a new configuration for longer than a forward may wait: the forward
/// expires on time, the node's own packet waits and goes out on the new settings.
#[test]
fn a_long_outage_expires_the_forward_and_keeps_the_own_packet() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    let ctl = port.control();
    let mut n = Node::new(port);
    drive(service, async {
        n.queue_both(&fake).await;
        fake.st().configure_ok = false;
        ctl.set_modem_config(modem(9));
        n.run(&fake, MAX_WAIT_MS - 10_000, 100).await;
        assert_eq!(n.d.pool().outbound_total(), 2, "no attempt used either up");
        assert!(n.h.lost.is_empty());
        n.assert_no_refusal();
        n.run(&fake, 20_000, 100).await;
        assert_eq!(n.h.lost, [FORWARD]);
        assert_eq!(n.d.pool().outbound_total(), 1);
        assert!(fake.st().tx_log.is_empty());
        assert_eq!(ctl.tx_blocked(), 0);

        fake.st().configure_ok = true;
        n.run(&fake, 40_000, 100).await;
        assert_eq!(n.h.lost, [FORWARD]);
        assert_eq!(n.d.pool().outbound_total(), 0);
        n.assert_no_refusal();
    });
    assert_eq!(fake.st().tx_log, [[9, 0, OWN]]);
    assert_eq!(fake.st().tx_cfgs, [modem(9)]);
}

/// A shorter outage: both packets go out, on the new settings only.
#[test]
fn both_packets_go_out_after_a_short_outage() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    let ctl = port.control();
    let mut n = Node::new(port);
    drive(service, async {
        n.queue_both(&fake).await;
        fake.st().configure_faults = 50;
        ctl.set_modem_config(modem(9));
        n.run(&fake, 10_000, 10).await;
        n.assert_no_refusal();
        assert!(n.h.lost.is_empty());
        assert_eq!(n.d.lbt_stats(0).forced, 0, "the channel was checked");
    });
    assert_eq!(fake.st().tx_log, [[9, 0, OWN], [9, 0, FORWARD]]);
    assert_eq!(fake.st().tx_cfgs, [modem(9); 2]);
}

/// Parameters the chip refuses close the transmit guard: both packets are dropped and counted,
/// as with every closed guard, and none of it looks like a busy channel.
#[test]
fn refused_parameters_drop_both_packets_as_a_closed_guard() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig_with(|s| s.refused_sf = Some(9));
    let ctl = port.control();
    let mut n = Node::new(port);
    drive(service, async {
        n.queue_both(&fake).await;
        ctl.set_modem_config(modem(9));
        n.run(&fake, 5_000, 10).await;
        assert_eq!(n.h.lost, [FORWARD, OWN]);
        assert_eq!(n.d.pool().outbound_total(), 0);
        assert_eq!(ctl.tx_blocked(), 2);
        n.assert_no_refusal();
    });
    assert!(fake.st().tx_log.is_empty());
}

/// Forwards that come in some other way (a bridge) while the radio is off its settings do not
/// take the places kept for the node's own packets.
#[test]
fn the_reserve_holds_while_the_radio_is_off_its_settings() {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig();
    let ctl = port.control();
    let mut n = Node::new(port);
    drive(service, async {
        until("ready", || n.d.radio().is_radio_ready()).await;
        fake.st().configure_ok = false;
        ctl.set_modem_config(modem(9));
        let mut p = Packet::default();
        assert!(try_parse_packet(&mut p, &[9, 0, FORWARD]));
        for _ in 0..40 {
            let now = MeshClock.millis();
            n.d.queue_inbound(&p, now).unwrap();
            n.run(&fake, 100, 50).await;
        }
        assert_eq!(n.d.pool().free_count(), usize::from(RESERVE));
        n.queue_own();
        assert_eq!(n.d.pool().outbound_total(), 32 - 8 + 1);
        n.assert_no_refusal();
    });
    assert!(fake.st().tx_log.is_empty());
}

/// A configuration asked for while the chip runs its own CAD, with more packets queued: the frame
/// in the chip finishes, or goes back if the channel is busy; all later ones use the new settings.
#[test]
fn a_request_during_cad_then_tx_moves_the_queue_to_the_new_settings() {
    for busy in [false, true] {
        let _c = clock();
        let Rig {
            fake,
            service,
            port,
            ..
        } = rig_with(|s| {
            let first = if busy { CadTx::Busy } else { CadTx::Started };
            s.cad_tx
                .extend([Ok(first), Ok(CadTx::Started), Ok(CadTx::Started)]);
        });
        let ctl = port.control();
        let mut n = Node::new(port);
        drive(service, async {
            n.queue_both(&fake).await;
            fake.st().request_in_cad = Some((ctl, modem(9)));
            n.run(&fake, 10_000, 10).await;
            assert_eq!(n.d.pool().outbound_total(), 0);
            assert!(n.h.lost.is_empty());
        });
        assert_eq!(fake.st().tx_log, [[9, 0, FORWARD], [9, 0, OWN]]);
        let first = if busy { modem(9) } else { modem(8) };
        assert_eq!(fake.st().tx_cfgs, [first, modem(9)]);
    }
}

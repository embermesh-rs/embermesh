//! QA: em-radio receive path with a hostile fake chip, plus timing arithmetic at extremes.
#![allow(missing_docs)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use core::future::{Future, poll_fn};
use core::task::Poll;

use em_radio::port::{RadioEvent, RadioShared, RadioWake};
use em_radio::timing::*;
use em_radio::{
    CadParams, ChipCaps, ChipInfo, Irq, LoRaChip, LoraChipKind, LoraHwCaps, ModemConfig, RadioPort,
    RadioService, radio_split,
};
use embassy_futures::select::{Either, select};
use embassy_futures::{block_on, yield_now};
use embassy_time::MockDriver;
use meshcore::radio::{Radio, RxMeta};

static CLOCK: Mutex<()> = Mutex::new(());
fn clock() -> MutexGuard<'static, ()> {
    let g = CLOCK.lock().unwrap_or_else(|e| e.into_inner());
    MockDriver::get().reset();
    g
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 33) as usize % n
    }
}

#[derive(Debug, Clone, Copy)]
struct FakeErr;

#[derive(Default)]
struct State {
    irqs: VecDeque<Irq>,
    frames: VecDeque<Result<(Vec<u8>, RxMeta), FakeErr>>,
    take_irq_calls: usize,
    rx_done_seen: usize,
    read_rx_calls: usize,
}

#[derive(Clone, Default)]
struct Chip(Arc<Mutex<State>>);
impl Chip {
    fn st(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl LoRaChip for Chip {
    type Error = FakeErr;
    async fn probe(&mut self) -> Result<ChipInfo, FakeErr> {
        Ok(ChipInfo {
            kind: LoraChipKind::Sx1262,
            version: 1,
        })
    }
    async fn init(&mut self, _: &LoraHwCaps) -> Result<(), FakeErr> {
        Ok(())
    }
    async fn configure(&mut self, _: &ModemConfig) -> Result<(), FakeErr> {
        Ok(())
    }
    async fn start_rx_continuous(&mut self) -> Result<(), FakeErr> {
        Ok(())
    }
    async fn wait_dio1(&mut self) -> Result<(), FakeErr> {
        poll_fn(|_| {
            if self.st().irqs.is_empty() {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        })
        .await
    }
    async fn take_irq(&mut self) -> Result<Irq, FakeErr> {
        let mut s = self.st();
        s.take_irq_calls += 1;
        let irq = s.irqs.pop_front().unwrap_or_default();
        if irq.contains(Irq::RX_DONE) {
            s.rx_done_seen += 1;
        }
        Ok(irq)
    }
    async fn irq_status(&mut self) -> Result<Irq, FakeErr> {
        Ok(self.st().irqs.front().copied().unwrap_or_default())
    }
    async fn clear_irq(&mut self, _: Irq) -> Result<(), FakeErr> {
        Ok(())
    }
    async fn read_rx(&mut self, buf: &mut [u8; 255]) -> Result<RxMeta, FakeErr> {
        let mut s = self.st();
        s.read_rx_calls += 1;
        let (data, meta) = s.frames.pop_front().ok_or(FakeErr)??;
        buf[..data.len()].copy_from_slice(&data);
        Ok(meta)
    }
    async fn cad(&mut self, _: &CadParams) -> Result<bool, FakeErr> {
        Ok(false)
    }
    async fn start_tx(&mut self, _: &[u8]) -> Result<(), FakeErr> {
        Ok(())
    }
    async fn standby(&mut self) -> Result<(), FakeErr> {
        Ok(())
    }
    async fn rssi_inst(&mut self) -> Result<i16, FakeErr> {
        Ok(-100)
    }
    fn caps(&self) -> ChipCaps {
        ChipCaps {
            needs_agc_reset: false,
            image_cal_on_temp: false,
            cad_base_peak: 22,
            ..ChipCaps::default()
        }
    }
}

#[derive(Default)]
struct Wake(AtomicU8);
impl RadioWake for Wake {
    fn wake(&self, ev: RadioEvent) {
        self.0.fetch_or(ev.bits(), Ordering::AcqRel);
    }
}

const HW: LoraHwCaps = LoraHwCaps {
    chip: LoraChipKind::Sx1262,
    tcxo: None,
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

fn rig() -> (Chip, RadioService<Chip>, RadioPort) {
    let chip = Chip::default();
    let wake: &'static Wake = Box::leak(Box::default());
    let shared: &'static RadioShared =
        Box::leak(Box::new(RadioShared::new(wake, Box::leak(Box::default()))));
    let (svc, port) = radio_split(chip.clone(), HW, modem(), shared);
    port.control().set_modem_config(modem());
    (chip, svc, port)
}

fn drive<F: Future>(service: RadioService<Chip>, script: F) -> F::Output {
    block_on(async move {
        match select(service.run(), script).await {
            Either::First(never) => match never {},
            Either::Second(out) => out,
        }
    })
}

async fn settle() {
    for _ in 0..200 {
        yield_now().await;
    }
}

fn meta(len: u8, snr: i8, rssi: i16) -> RxMeta {
    RxMeta {
        len,
        snr_q4: snr,
        rssi_dbm: rssi,
    }
}

/// Every RX_DONE the chip reports ends up as exactly one `recv` or `recv_errors`, and a
/// full RX queue drops the newest frame rather than blocking or panicking.
#[test]
fn rx_done_burst_larger_than_queue_is_counted_and_drops() {
    let _c = clock();
    let (chip, svc, mut port) = rig();
    drive(svc, async {
        while !port.is_in_recv_mode() {
            yield_now().await;
        }
        for i in 0..40u8 {
            let mut s = chip.st();
            s.frames.push_back(Ok((vec![i; 10], meta(10, 0, -90))));
            s.irqs.push_back(Irq::RX_DONE);
        }
        settle().await;
        let st = port.stats();
        assert_eq!(chip.st().rx_done_seen, 40);
        assert_eq!(st.recv + st.recv_errors, 40, "{st:?}");
        assert_eq!(st.recv as usize, em_radio::port::RX_QUEUE_LEN);
        let mut buf = [0u8; 255];
        let mut n = 0;
        while let Some(m) = port.recv_raw(&mut buf) {
            assert_eq!(m.len, 10);
            assert_eq!(buf[0], n as u8, "FIFO order");
            n += 1;
        }
        assert_eq!(n, em_radio::port::RX_QUEUE_LEN);
    });
}

#[test]
fn hostile_metadata_never_panics_in_port() {
    let _c = clock();
    let (chip, svc, mut port) = rig();
    drive(svc, async {
        while !port.is_in_recv_mode() {
            yield_now().await;
        }
        let cases = [
            (255u8, i8::MIN, i16::MIN),
            (255, i8::MAX, i16::MAX),
            (1, 0, 0),
            (0, 0, 0),
            (254, -1, -1),
        ];
        for (len, snr, rssi) in cases {
            {
                let mut s = chip.st();
                s.frames
                    .push_back(Ok((vec![0xAA; usize::from(len)], meta(len, snr, rssi))));
                s.irqs.push_back(Irq::RX_DONE);
            }
            settle().await;
            let mut buf = [0u8; 255];
            let m = port.recv_raw(&mut buf).expect("frame queued");
            assert_eq!(m.len, len);
            let _ = port.last_snr();
            let _ = port.last_rssi();
            let score = port.packet_score(f32::from(snr) / 4.0, usize::from(len));
            assert!((0.0..=1.0).contains(&score), "score {score}");
            let _ = port.est_airtime_ms(usize::from(len));
        }
    });
}

#[test]
fn random_irq_storm_keeps_service_alive_and_conserves_frames() {
    let _c = clock();
    let (chip, svc, mut port) = rig();
    drive(svc, async {
        while !port.is_in_recv_mode() {
            yield_now().await;
        }
        let mut r = Rng(0xBAD);
        let mut drained = 0u32;
        for round in 0..300 {
            // an irq storm of arbitrary bit combinations; some RX_DONE have no frame behind them
            let n = 1 + r.below(6);
            for _ in 0..n {
                let bits = (r.next() as u16) & 0x3FF;
                let irq = Irq::from_bits_truncate(bits);
                let mut s = chip.st();
                if irq.contains(Irq::RX_DONE) && r.below(4) != 0 {
                    s.frames.push_back(if r.below(8) == 0 {
                        Err(FakeErr)
                    } else {
                        let len = 1 + r.below(255);
                        Ok((
                            vec![r.next() as u8; len],
                            meta(len as u8, r.next() as i8, r.next() as i16),
                        ))
                    });
                }
                s.irqs.push_back(irq);
            }
            settle().await;
            let mut buf = [0u8; 255];
            while port.recv_raw(&mut buf).is_some() {
                drained += 1;
            }
            if !port.is_in_recv_mode() {
                // An empty IRQ stops DIO1 servicing by design; recovery must restore RX.
                port.recover_rx_state();
                settle().await;
                assert!(
                    port.is_in_recv_mode(),
                    "recover_rx_state did not restore RX at round {round}"
                );
            }
            let _ = port.is_receiving();
        }
        let st = port.stats();
        assert_eq!(st.recv, drained, "frames queued vs drained");
        // each RX_DONE accounted for exactly once
        assert_eq!(
            u64::from(st.recv + st.recv_errors),
            chip.st().rx_done_seen as u64,
            "stats {st:?}"
        );
    });
}

// ---------------- timing arithmetic ----------------

fn cfg(sf: u8, bw: u32, cr: u8, pre: u16) -> ModemConfig {
    ModemConfig {
        freq_hz: 0,
        bw_hz: bw,
        sf,
        cr,
        tx_power_dbm: 0,
        sync_word: 0,
        preamble_len: pre,
    }
}

#[test]
fn timing_functions_total_over_whole_parameter_space() {
    let bws = [0u32, 1, 7_800, 62_500, 125_000, 500_000, 812_000, u32::MAX];
    for sf in 0..=255u8 {
        for &bw in &bws {
            for cr in [0u8, 4, 5, 8, 9, 255] {
                for pre in [0u16, 8, 32, u16::MAX] {
                    let c = cfg(sf, bw, cr, pre);
                    for len in [0usize, 1, 2, 100, 254, 255, 256, 65_535] {
                        let _ = time_on_air_ms(&c, len);
                        let _ = tx_timeout_ms(&c, len);
                        let _ = em_radio::service::tx_wait_budget_ms(&c, len);
                    }
                }
            }
            let _ = preamble_grace_ms(sf, bw, u16::MAX);
            let _ = max_payload_ms(sf, bw);
            let _ = cad_timeout_ms(sf, bw, 255);
            let _ = ldro_enabled(sf, bw);
        }
    }
}

#[test]
fn time_on_air_is_monotone_in_length() {
    for sf in 5..=12u8 {
        for bw in [7_800u32, 62_500, 125_000, 250_000, 500_000] {
            for cr in 5..=8u8 {
                let c = cfg(sf, bw, cr, 32);
                let mut prev = 0;
                for len in 0..=255usize {
                    let t = time_on_air_ms(&c, len);
                    assert!(t >= prev, "sf{sf} bw{bw} cr{cr} len{len}: {t} < {prev}");
                    prev = t;
                }
            }
        }
    }
}

/// `time_on_air_ms` claims to saturate on absurd lengths. It must not overflow or panic.
#[test]
fn time_on_air_survives_usize_max_length() {
    for sf in [5u8, 6, 12] {
        for bw in [1u32, 62_500, u32::MAX] {
            for cr in [5u8, 8] {
                let c = cfg(sf, bw, cr, u16::MAX);
                let _ = time_on_air_ms(&c, usize::MAX);
                let _ = time_on_air_ms(&c, usize::MAX / 16);
                let _ = time_on_air_ms(&c, 1 << 60);
            }
        }
    }
}

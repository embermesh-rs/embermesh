//! `PortRadio`: a zero-sized `meshcore::radio::Radio` that forwards to a static
//! [`RadioPort`], so the role's blank can be const-constructed.

use core::cell::RefCell;

use em_radio::RadioPort;
use embassy_sync::blocking_mutex::Mutex;
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::radio::{Radio, RadioStats, RxMeta, TxOutcome, TxStartError};

use crate::ThreadMode;

static PORT: Mutex<ThreadMode, RefCell<Option<RadioPort>>> = Mutex::new(RefCell::new(None));

/// Installs the radio port. Call once, before the role boots.
///
/// # Panics
///
/// If called from interrupt context on the device (the mutex asserts thread mode).
pub fn install_port(p: RadioPort) {
    PORT.lock(|c| *c.borrow_mut() = Some(p));
}

/// Runs `f` on the installed port, or returns `none` if there is none yet.
fn with_port<T>(none: T, f: impl FnOnce(&mut RadioPort) -> T) -> T {
    PORT.lock(|c| c.borrow_mut().as_mut().map_or(none, f))
}

/// The mesh task's radio: every method forwards to the installed port. Before
/// [`install_port`] it behaves as a radio that is not ready.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PortRadio;

// A method left out here would silently get the trait's default on every node.
#[deny(clippy::missing_trait_methods)]
impl Radio for PortRadio {
    fn recv_raw(&mut self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        with_port(None, |p| p.recv_raw(buf))
    }
    fn est_airtime_ms(&self, len: usize) -> u32 {
        with_port(0, |p| p.est_airtime_ms(len))
    }
    fn packet_score(&self, snr: f32, len: usize) -> f32 {
        with_port(0.0, |p| p.packet_score(snr, len))
    }
    fn start_send_raw(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        with_port(Err(TxStartError::NotReady), |p| p.start_send_raw(frame))
    }
    fn take_send_outcome(&mut self) -> Option<TxOutcome> {
        with_port(None, |p| p.take_send_outcome())
    }
    fn is_tx_active(&self) -> bool {
        with_port(false, |p| p.is_tx_active())
    }
    fn on_send_finished(&mut self) {
        with_port((), |p| p.on_send_finished());
    }
    fn is_in_recv_mode(&self) -> bool {
        with_port(false, |p| p.is_in_recv_mode())
    }
    fn is_receiving(&mut self) -> bool {
        with_port(false, |p| p.is_receiving())
    }
    fn is_radio_ready(&self) -> bool {
        with_port(false, |p| p.is_radio_ready())
    }
    fn recover_rx_state(&mut self) {
        with_port((), |p| p.recover_rx_state());
    }
    fn noise_floor(&self) -> i16 {
        with_port(0, |p| p.noise_floor())
    }
    fn trigger_noise_floor_calibrate(&mut self, threshold: i16) {
        with_port((), |p| p.trigger_noise_floor_calibrate(threshold));
    }
    fn last_rssi(&self) -> f32 {
        with_port(0.0, |p| p.last_rssi())
    }
    fn last_snr(&self) -> f32 {
        with_port(0.0, |p| p.last_snr())
    }
    fn ms_until_maintenance(&self, now: u32) -> Option<u32> {
        with_port(None, |p| p.ms_until_maintenance(now))
    }
    fn maintenance(&mut self, now: u32) {
        with_port((), |p| p.maintenance(now));
    }
    fn stats(&self) -> RadioStats {
        with_port(RadioStats::default(), |p| p.stats())
    }
    fn lbt_slot_ms(&self) -> u32 {
        with_port(0, |p| p.lbt_slot_ms())
    }
    fn rx_end_seq(&self) -> u32 {
        with_port(0, |p| p.rx_end_seq())
    }
    fn last_rx_end_ms(&self) -> u32 {
        with_port(0, |p| p.last_rx_end_ms())
    }
    fn last_rx_start_ms(&self) -> u32 {
        with_port(0, |p| p.last_rx_start_ms())
    }
    fn start_send_raw_no_lbt(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        with_port(Err(TxStartError::NotReady), |p| {
            p.start_send_raw_no_lbt(frame)
        })
    }
}

/// A fake chip and a service rig for host tests of the port and the control adapter.
#[cfg(test)]
pub(crate) mod testchip {
    extern crate std;

    use core::task::Poll;
    use std::boxed::Box;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::vec::Vec;

    use em_radio::{
        CadParams, ChipCaps, ChipInfo, Irq, LoRaChip, LoraChipKind, LoraHwCaps, ModemConfig,
        PaMode, RadioPort, RadioService, RadioShared, RxMeta, radio_split,
    };
    use embassy_futures::select::{Either, select};
    use embassy_futures::{block_on, yield_now};

    use crate::signals::MeshSignals;

    /// What the fake chip saw.
    #[derive(Debug, Default)]
    pub struct State {
        pub configs: Vec<ModemConfig>,
        /// How `configure` fails; [`FakeErr::Refused`] once.
        pub fault: Option<FakeErr>,
        pub boosts: Vec<bool>,
        pub slept: bool,
        /// The fake board wires an FEM receive-path select.
        pub fem_capable: bool,
        /// Every FEM RX gain the service applied.
        pub fems: Vec<bool>,
        /// Channel checks and transmit starts.
        pub cads: u32,
        pub txs: u32,
        /// Interrupts still to raise on DIO1, oldest first.
        pub irqs: VecDeque<Irq>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FakeErr {
        Fault,
        /// The parameters themselves were refused.
        Refused,
    }

    /// A chip that accepts everything and raises DIO1 only for the test's [`State::irqs`].
    #[derive(Debug, Clone, Default)]
    pub struct Fake(Arc<Mutex<State>>);

    impl Fake {
        pub fn st(&self) -> MutexGuard<'_, State> {
            self.0.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// Yields to the service until `cond` holds.
        pub async fn until(&self, what: &str, cond: impl Fn(&State) -> bool) {
            for _ in 0..10_000 {
                if cond(&self.st()) {
                    return;
                }
                yield_now().await;
            }
            panic!("timed out waiting for {what}");
        }
    }

    impl LoRaChip for Fake {
        type Error = FakeErr;

        async fn probe(&mut self) -> Result<ChipInfo, FakeErr> {
            Ok(ChipInfo {
                kind: LoraChipKind::Sx1262,
                version: 1,
            })
        }
        async fn init(&mut self, _hw: &LoraHwCaps) -> Result<(), FakeErr> {
            Ok(())
        }
        async fn configure(&mut self, cfg: &ModemConfig) -> Result<(), FakeErr> {
            let mut st = self.st();
            st.configs.push(*cfg);
            if st.fault == Some(FakeErr::Refused) {
                st.fault = None;
                return Err(FakeErr::Refused);
            }
            st.fault.map_or(Ok(()), Err)
        }
        fn is_config_refused(e: &FakeErr) -> bool {
            *e == FakeErr::Refused
        }
        async fn start_rx_continuous(&mut self) -> Result<(), FakeErr> {
            Ok(())
        }
        async fn wait_dio1(&mut self) -> Result<(), FakeErr> {
            // The test script yields, which polls this again.
            core::future::poll_fn(|_| match self.st().irqs.is_empty() {
                true => Poll::Pending,
                false => Poll::Ready(Ok(())),
            })
            .await
        }
        async fn take_irq(&mut self) -> Result<Irq, FakeErr> {
            Ok(self.st().irqs.pop_front().unwrap_or(Irq::empty()))
        }
        async fn irq_status(&mut self) -> Result<Irq, FakeErr> {
            Ok(Irq::empty())
        }
        async fn clear_irq(&mut self, _irq: Irq) -> Result<(), FakeErr> {
            Ok(())
        }
        async fn read_rx(&mut self, _buf: &mut [u8; 255]) -> Result<RxMeta, FakeErr> {
            Err(FakeErr::Fault)
        }
        async fn cad(&mut self, _p: &CadParams) -> Result<bool, FakeErr> {
            self.st().cads += 1;
            Ok(false)
        }
        async fn start_tx(&mut self, _data: &[u8]) -> Result<(), FakeErr> {
            self.st().txs += 1;
            Ok(())
        }
        async fn standby(&mut self) -> Result<(), FakeErr> {
            Ok(())
        }
        async fn rssi_inst(&mut self) -> Result<i16, FakeErr> {
            Ok(-100)
        }
        async fn set_rx_boosted(&mut self, on: bool) -> Result<(), FakeErr> {
            self.st().boosts.push(on);
            Ok(())
        }
        async fn sleep(&mut self) -> Result<(), FakeErr> {
            self.st().slept = true;
            Ok(())
        }
        fn fem_rx_gain_supported(&self) -> bool {
            self.st().fem_capable
        }
        fn set_fem_rx_gain(&mut self, on: bool) -> bool {
            let mut st = self.st();
            if st.fem_capable {
                st.fems.push(on);
            }
            st.fem_capable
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

    /// The board wiring the rig uses (SX1262, 22 dBm).
    pub const fn hw() -> LoraHwCaps {
        LoraHwCaps {
            chip: LoraChipKind::Sx1262,
            tcxo: None,
            dio2_rf_switch: true,
            rx_tx_enable_pins: false,
            max_power_dbm: 22,
            regulator_dcdc: true,
            pa_mode: PaMode::Table,
        }
    }

    /// A service over a [`Fake`], its port and the mesh signals it wakes.
    pub struct Rig {
        pub fake: Fake,
        pub service: RadioService<Fake>,
        pub port: RadioPort,
    }

    /// The initial modem configuration of the rig (22 dBm).
    pub fn initial() -> ModemConfig {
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

    pub fn rig() -> Rig {
        rig_with(Fake::default())
    }

    /// [`rig`] over a fake board with an FEM receive-path select.
    pub fn rig_fem() -> Rig {
        let fake = Fake::default();
        fake.st().fem_capable = true;
        rig_with(fake)
    }

    fn rig_with(fake: Fake) -> Rig {
        let signals: &'static MeshSignals = Box::leak(Box::new(MeshSignals::new()));
        let shared: &'static RadioShared = Box::leak(Box::new(RadioShared::new(
            signals,
            Box::leak(Box::default()),
        )));
        let (service, port) = radio_split(fake.clone(), hw(), initial(), shared);
        // The rig transmits; the gate has its own tests (radio_ctl.rs).
        port.control().set_tx_open(true);
        Rig {
            fake,
            service,
            port,
        }
    }

    /// Runs the service alongside `script` until the script ends.
    pub fn drive<F: core::future::Future>(service: RadioService<Fake>, script: F) -> F::Output {
        block_on(async move {
            match select(service.run(), script).await {
                Either::First(never) => match never {},
                Either::Second(out) => out,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use em_radio::Irq;

    use super::testchip::{Rig, drive, initial, rig};
    use super::*;
    use crate::signals::CLOCK_LOCK;

    /// One test owns the static port: before and after `install_port`.
    #[test]
    fn forwards_to_the_installed_port() {
        let _g = CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Rig {
            fake,
            service,
            port,
            ..
        } = rig();
        let mut r = PortRadio;
        let mut buf = [0u8; MAX_TRANS_UNIT];

        // Before install: a radio that is not ready.
        assert!(!r.is_radio_ready());
        assert!(!r.is_tx_active());
        assert!(!r.is_in_recv_mode());
        assert!(!r.is_receiving());
        assert_eq!(r.recv_raw(&mut buf), None);
        assert_eq!(r.start_send_raw(&[1, 2, 3]), Err(TxStartError::NotReady));
        assert_eq!(r.take_send_outcome(), None);
        assert_eq!(r.est_airtime_ms(20), 0);
        assert_eq!(r.noise_floor(), 0);
        assert_eq!(r.ms_until_maintenance(0), None);
        assert_eq!(r.stats(), RadioStats::default());
        assert_eq!(r.lbt_slot_ms(), 0);
        assert_eq!((r.rx_end_seq(), r.last_rx_end_ms()), (0, 0));
        assert_eq!(r.start_send_raw_no_lbt(&[1]), Err(TxStartError::NotReady));
        r.on_send_finished();
        r.recover_rx_state();
        r.maintenance(0);
        r.trigger_noise_floor_calibrate(3);

        port.control().set_modem_config(initial());
        install_port(port);
        drive(service, async {
            fake.until("configured", |s| !s.configs.is_empty()).await;
            for _ in 0..50 {
                embassy_futures::yield_now().await;
            }
            assert!(r.is_radio_ready());
            assert!(r.is_in_recv_mode());
            assert!(r.est_airtime_ms(20) > 0);
            assert_eq!(r.recv_raw(&mut buf), None);
            // SF8 at 62.5 kHz: a 4-symbol channel check plus the turnaround.
            assert_eq!(r.lbt_slot_ms(), 20);
            // A reception that ends, even in an error, is reported with its time. Where a damaged
            // frame began is not known.
            fake.st().irqs.push_back(Irq::CRC_ERR);
            fake.until("the interrupt", |s| s.irqs.is_empty()).await;
            for _ in 0..50 {
                embassy_futures::yield_now().await;
            }
            assert_eq!(r.rx_end_seq(), 1);
            assert_ne!(r.last_rx_end_ms(), 0);
            assert_eq!(r.last_rx_start_ms(), 0);
            // A send without listen-before-talk reaches the chip without a channel check.
            assert_eq!(r.start_send_raw_no_lbt(&[1, 2, 3]), Ok(()));
            fake.until("the transmit", |s| s.txs == 1).await;
            assert_eq!(fake.st().cads, 0);
            fake.st().irqs.push_back(Irq::TX_DONE);
            for _ in 0..50 {
                embassy_futures::yield_now().await;
            }
            assert!(!r.is_tx_active());
            // A transmission is accepted and keeps the port busy.
            assert_eq!(r.start_send_raw(&[1, 2, 3]), Ok(()));
            assert!(r.is_tx_active());
            assert_eq!(r.start_send_raw(&[4]), Err(TxStartError::Busy));
        });
    }
}

//! Battery sampling on SAADC (gain 1/6, internal reference, 12 bit, 10 us acquisition), as
//! ZephCore's `ZephyrBoard::getBattMilliVolts`: enable the divider if it is switched, let it
//! settle, average eight samples, `mV = raw * mult / 4096`.

use embassy_nrf::Peri;
use embassy_nrf::gpio::{Level, Output};
use embassy_nrf::peripherals::SAADC;
use embassy_nrf::saadc::{self, ChannelConfig, Config, Saadc};
use embassy_time::Timer;

use super::irq::Irqs;
use crate::board::{BatteryHw, EnableMode};
use crate::pure::battery::{average_raw, battery_mv};

/// Samples averaged per reading (ZephCore `VBAT_ADC_SAMPLES`).
const SAMPLES: i32 = 8;

/// The battery channel and its divider enable.
pub struct BatterySampler {
    saadc: Saadc<'static, 1>,
    enable: Option<Output<'static>>,
    mode: Option<EnableMode>,
    mult: u32,
}

impl core::fmt::Debug for BatterySampler {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BatterySampler")
            .field("mode", &self.mode)
            .field("mult", &self.mult)
            .finish_non_exhaustive()
    }
}

impl BatterySampler {
    /// Configures the channel and calibrates the SAADC.
    pub async fn new(saadc: Peri<'static, SAADC>, hw: BatteryHw) -> Self {
        let mut cfg = ChannelConfig::single_ended(hw.ain);
        cfg.gain = saadc::Gain::Gain1_6;
        cfg.reference = saadc::Reference::Internal;
        cfg.time = saadc::Time::_10US;
        let saadc = Saadc::new(saadc, Irqs, Config::default(), [cfg]);
        saadc.calibrate().await;
        Self {
            saadc,
            enable: hw.enable,
            mode: hw.spec.enable,
            mult: hw.spec.mult,
        }
    }

    /// Takes one reading in millivolts, or `None` if no sample was usable.
    pub async fn sample_mv(&mut self) -> Option<u16> {
        // The enable pin is active-high on the boards that switch it (T1 P0.11).
        if let (Some(EnableMode::PerReadHigh { settle_us }), Some(pin)) =
            (self.mode, self.enable.as_mut())
        {
            pin.set_level(Level::High);
            Timer::after_micros(u64::from(settle_us)).await;
        }
        let mut buf = [0i16; SAMPLES as usize];
        for slot in &mut buf {
            let mut one = [0i16; 1];
            self.saadc.sample(&mut one).await;
            *slot = one[0];
        }
        if let (Some(EnableMode::PerReadHigh { .. }), Some(pin)) = (self.mode, self.enable.as_mut())
        {
            pin.set_level(Level::Low);
        }
        average_raw(&buf).map(|raw| battery_mv(raw, self.mult))
    }
}

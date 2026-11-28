//! Battery sampling on the nRF54L SAADC (P7-DESIGN I2): gain 2/8 (1/4) on the internal 0.9 V
//! reference, so the full scale is 3.6 V as on the nRF52's 1/6 of 0.6 V and the boards' `mult`
//! keeps its meaning; 12 bit, hardware oversampling x8 (burst), 10 us acquisition. As ZephCore's
//! `ZephyrBoard::getBattMilliVolts`: enable the divider if it is switched, let it settle, average
//! eight readings, `mV = raw * mult / 4096`.

use embassy_nrf::Peri;
use embassy_nrf::gpio::{Level, Output};
use embassy_nrf::peripherals::SAADC;
use embassy_nrf::saadc::{self, ChannelConfig, Config, Saadc};
use embassy_time::Timer;

use super::irq::Irqs;
use crate::board::{BatteryHw, EnableMode};
use crate::pure::battery::{average_raw, battery_mv};

/// Readings averaged per sample (ZephCore `VBAT_ADC_SAMPLES`).
const SAMPLES: usize = 8;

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
        let mut ch = ChannelConfig::single_ended(hw.ain);
        ch.gain = saadc::Gain::Gain2_8;
        ch.reference = saadc::Reference::Internal;
        ch.time = saadc::Time::_10US;
        let mut cfg = Config::default();
        cfg.resolution = saadc::Resolution::_12bit;
        cfg.oversample = saadc::Oversample::Over8x;
        let saadc = Saadc::new(saadc, Irqs, cfg, [ch]);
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
        // The enable pin is active-high on the boards that switch it per read.
        if let (Some(EnableMode::PerReadHigh { settle_us }), Some(pin)) =
            (self.mode, self.enable.as_mut())
        {
            pin.set_level(Level::High);
            Timer::after_micros(u64::from(settle_us)).await;
        }
        let mut buf = [0i16; SAMPLES];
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

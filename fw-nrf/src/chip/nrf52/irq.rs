//! Interrupt bindings, priorities and the radio executor.
//!
//! | Priority | Owner |
//! |---|---|
//! | P0 | MPSL only: RADIO, TIMER0, RTC0 |
//! | P1 | unused |
//! | P2 | RTC1 time driver, GPIOTE (DIO1/BUSY), SPIM2 (LoRa), USBD, QSPI, UARTE0 (GPS, feature `gps`; bridge, `rs232-bridge`), TWIM0 (environment sensors, `env-sensors`) |
//! | P3 | `EGU1_SWI1`: [`RADIO_EXECUTOR`] running `RadioService::run` |
//! | P4 | `EGU0_SWI0` (MPSL low priority), `CLOCK_POWER` (MPSL clock and VBUS) |
//! | P5 | SAADC |
//! | thread | the thread executor |
//!
//! MPSL sets its own priorities when it is created; [`init_priorities`] sets the rest.

use super::usbpower::UsbPowerHandler;
use crate::board::BoardSpec;
use embassy_executor::InterruptExecutor;
use embassy_nrf::config::{Config, Debug, HfclkSource, LfclkSource};
use embassy_nrf::interrupt as hal_irq;
use embassy_nrf::interrupt::{InterruptExt, Priority};
use embassy_nrf::pac::interrupt;
use embassy_nrf::{bind_interrupts, peripherals, saadc, spim, usb};
use nrf_sdc::mpsl;

/// Priority of the time driver, GPIOTE, SPIM2, USBD and QSPI.
pub const PRIO_PERIPHERAL: Priority = Priority::P2;
/// Priority of the radio executor (`EGU1_SWI1`).
pub const PRIO_RADIO_EXECUTOR: Priority = Priority::P3;
/// Priority of the SAADC.
pub const PRIO_SAADC: Priority = Priority::P5;

bind_interrupts!(
    /// Every interrupt the firmware binds. MPSL owns the CLOCK events and [`UsbPowerHandler`] the
    /// POWER USB events (the split of nRF Connect SDK's shared POWER_CLOCK handler).
    pub struct Irqs {
        EGU0_SWI0 => mpsl::LowPrioInterruptHandler;
        CLOCK_POWER => mpsl::ClockInterruptHandler, UsbPowerHandler;
        RADIO => mpsl::HighPrioInterruptHandler;
        TIMER0 => mpsl::HighPrioInterruptHandler;
        RTC0 => mpsl::HighPrioInterruptHandler;
        USBD => usb::InterruptHandler<peripherals::USBD>;
        SPI2 => spim::InterruptHandler<peripherals::SPI2>;
        #[cfg(any(feature = "gps", feature = "rs232-bridge"))]
        UARTE0 => embassy_nrf::buffered_uarte::InterruptHandler<peripherals::UARTE0>;
        #[cfg(feature = "env-sensors")]
        TWISPI0 => embassy_nrf::twim::InterruptHandler<peripherals::TWISPI0>;
        SAADC => saadc::InterruptHandler;
        #[cfg(feature = "qspi")]
        QSPI => embassy_nrf::qspi::InterruptHandler<peripherals::QSPI>;
    }
);

/// Runs `RadioService::run` (interrupt `EGU1_SWI1`, priority P3), so DIO1 is serviced whatever
/// the thread executor is doing (a blocking flash call, a long storage rewrite).
pub static RADIO_EXECUTOR: InterruptExecutor = InterruptExecutor::new();

#[interrupt]
#[allow(non_snake_case)]
unsafe fn EGU1_SWI1() {
    // SAFETY: `EGU1_SWI1` is used by nothing else and is the interrupt `RADIO_EXECUTOR` is
    // started on (`start_radio_executor`); `on_interrupt` is only ever called from this handler,
    // which is what `InterruptExecutor` requires.
    unsafe { RADIO_EXECUTOR.on_interrupt() }
}

/// The HAL configuration: internal HFCLK (MPSL starts the HFXO), external 32.768 kHz crystal,
/// time driver and GPIOTE at P2 (P0 belongs to MPSL), UICR untouched, and the DC-DC of REG1
/// (`DCDCEN`) on a board whose spec says it has the inductor (all four ZephCore boards do:
/// `&reg1 { regulator-initial-mode = <NRF5X_REG_MODE_DCDC>; }`).
pub fn hal_config(spec: &BoardSpec) -> Config {
    let mut cfg = Config::default();
    cfg.dcdc.reg1 = spec.nrf_dcdc_reg1;
    cfg.hfclk_source = HfclkSource::Internal;
    cfg.lfclk_source = LfclkSource::ExternalXtal;
    cfg.time_interrupt_priority = PRIO_PERIPHERAL;
    cfg.gpiote_interrupt_priority = PRIO_PERIPHERAL;
    cfg.debug = Debug::NotConfigured;
    cfg
}

/// Sets the priorities of the interrupts this firmware owns (MPSL sets its own).
pub fn init_priorities() {
    hal_irq::USBD.set_priority(PRIO_PERIPHERAL);
    hal_irq::SPI2.set_priority(PRIO_PERIPHERAL);
    #[cfg(any(feature = "gps", feature = "rs232-bridge"))]
    hal_irq::UARTE0.set_priority(PRIO_PERIPHERAL);
    #[cfg(feature = "env-sensors")]
    hal_irq::TWISPI0.set_priority(PRIO_PERIPHERAL);
    #[cfg(feature = "display")]
    hal_irq::SPIM3.set_priority(PRIO_PERIPHERAL);
    #[cfg(feature = "qspi")]
    hal_irq::QSPI.set_priority(PRIO_PERIPHERAL);
    hal_irq::SAADC.set_priority(PRIO_SAADC);
}

/// Starts [`RADIO_EXECUTOR`] on `EGU1_SWI1` at P3 and returns its spawner.
pub fn start_radio_executor() -> embassy_executor::SendSpawner {
    hal_irq::EGU1_SWI1.set_priority(PRIO_RADIO_EXECUTOR);
    RADIO_EXECUTOR.start(hal_irq::EGU1_SWI1)
}

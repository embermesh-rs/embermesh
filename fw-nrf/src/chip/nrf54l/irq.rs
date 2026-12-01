//! Interrupt bindings, priorities and the radio executor of the nRF54L15.
//!
//! | Priority | Owner |
//! |---|---|
//! | P0 | MPSL only: RADIO_0, TIMER10, GRTC_3 |
//! | P1 | unused |
//! | P2 | GRTC_2 time driver (CC\[0\]), GPIOTE20/30 (DIO1/BUSY), SERIAL00 or SERIAL22 (the board's LoRa SPIM), SERIAL20 (UARTE20, wired link) |
//! | P3 | `SWI01`: [`RADIO_EXECUTOR`] running `RadioService::run` |
//! | P4 | `SWI00` (MPSL low priority), `CLOCK_POWER` (MPSL clock) |
//! | P5 | SAADC |
//! | thread | the thread executor |
//!
//! MPSL sets its own priorities when it is created; [`init_priorities`] sets the rest. CRACEN is
//! used blocking and binds no interrupt.

use crate::board::BoardSpec;
use embassy_executor::InterruptExecutor;
use embassy_nrf::config::{ClockSpeed, Config, Debug, FlprReset, HfclkSource, LfclkSource};
use embassy_nrf::interrupt as hal_irq;
use embassy_nrf::interrupt::{InterruptExt, Priority};
use embassy_nrf::pac::interrupt;
use embassy_nrf::{bind_interrupts, buffered_uarte, peripherals, saadc, spim};
use nrf_sdc::mpsl;

/// Priority of the time driver, GPIOTE, the LoRa SPIM (either instance) and the wired UARTE.
pub const PRIO_PERIPHERAL: Priority = Priority::P2;
/// Priority of the radio executor (`SWI01`).
pub const PRIO_RADIO_EXECUTOR: Priority = Priority::P3;
/// Priority of the SAADC.
pub const PRIO_SAADC: Priority = Priority::P5;

bind_interrupts!(
    /// Every interrupt the firmware binds. MPSL owns the CLOCK_POWER events (nothing else uses
    /// POWER interrupts on this chip: there is no USB VBUS).
    pub struct Irqs {
        SWI00 => mpsl::LowPrioInterruptHandler;
        CLOCK_POWER => mpsl::ClockInterruptHandler;
        RADIO_0 => mpsl::HighPrioInterruptHandler;
        TIMER10 => mpsl::HighPrioInterruptHandler;
        GRTC_3 => mpsl::HighPrioInterruptHandler;
        SERIAL00 => spim::InterruptHandler<peripherals::SERIAL00>;
        SERIAL22 => spim::InterruptHandler<peripherals::SERIAL22>;
        SERIAL20 => buffered_uarte::InterruptHandler<peripherals::SERIAL20>;
        SAADC => saadc::InterruptHandler;
    }
);

/// Runs `RadioService::run` (interrupt `SWI01`, priority P3), so DIO1 is serviced whatever the
/// thread executor is doing (a blocking flash call, a long storage rewrite).
pub static RADIO_EXECUTOR: InterruptExecutor = InterruptExecutor::new();

#[interrupt]
#[allow(non_snake_case)]
unsafe fn SWI01() {
    // SAFETY: `SWI01` is used by nothing else (MPSL's low-priority interrupt is `SWI00`) and is
    // the interrupt `RADIO_EXECUTOR` is started on (`start_radio_executor`); `on_interrupt` is
    // only ever called from this handler, which is what `InterruptExecutor` requires.
    unsafe { RADIO_EXECUTOR.on_interrupt() }
}

/// The HAL configuration: CPU at 128 MHz (MPSL asserts it), internal HFCLK (MPSL starts the
/// HFXO on demand), the 32.768 kHz crystal, the time driver and GPIOTE at P2 (P0 belongs to
/// MPSL), the FLPR stopped (its RAM is ours), and debug allowed through TAMPC (UICR is never
/// written; `soc::post_init` completes the nrfx TAMPC sequence). The DC-DC is always on with
/// embassy-nrf on this chip (the chip falls back to LDO without an inductor), so
/// `BoardSpec::nrf_dcdc_reg1` is not read.
pub fn hal_config(_spec: &BoardSpec) -> Config {
    let mut cfg = Config::default();
    cfg.clock_speed = ClockSpeed::CK128;
    cfg.hfclk_source = HfclkSource::Internal;
    cfg.lfclk_source = LfclkSource::ExternalXtal;
    cfg.time_interrupt_priority = PRIO_PERIPHERAL;
    cfg.gpiote_interrupt_priority = PRIO_PERIPHERAL;
    cfg.debug = Debug::Allowed;
    cfg.flpr_reset = FlprReset::Reset;
    cfg
}

/// Sets the priorities of the interrupts this firmware owns (MPSL sets its own).
pub fn init_priorities() {
    hal_irq::SERIAL00.set_priority(PRIO_PERIPHERAL);
    hal_irq::SERIAL22.set_priority(PRIO_PERIPHERAL);
    hal_irq::SERIAL20.set_priority(PRIO_PERIPHERAL);
    hal_irq::SAADC.set_priority(PRIO_SAADC);
}

/// Starts [`RADIO_EXECUTOR`] on `SWI01` at P3 and returns its spawner.
pub fn start_radio_executor() -> embassy_executor::SendSpawner {
    hal_irq::SWI01.set_priority(PRIO_RADIO_EXECUTOR);
    RADIO_EXECUTOR.start(hal_irq::SWI01)
}

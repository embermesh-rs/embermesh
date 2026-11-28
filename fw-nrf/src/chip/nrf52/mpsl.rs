//! MPSL and SoftDevice Controller bring-up (P4-DESIGN section 1, decision 81).
//!
//! MPSL runs in every build: it owns RADIO, TIMER0 and RTC0 at priority P0 and manages the clocks
//! and flash timeslots. The SoftDevice Controller is built only in companion builds. Init order,
//! as spike S1: HAL, MPSL, HFXO through MPSL, then (companion) the controller.

use nrf_sdc::mpsl::{self, MultiprotocolServiceLayer};
use nrf_sdc::{self as sdc, SoftdeviceController};
use static_cell::StaticCell;

use super::irq::Irqs;
use super::rng::SdcRng;
use super::{MpslParts, SdcParts};

/// Bytes reserved for the SoftDevice Controller (companion builds only). `build()` refuses a
/// smaller buffer; a larger one is logged as a warning.
pub const SDC_MEM_BYTES: usize = 8 * 1024;
/// SDC ACL buffers: 251-byte LL payloads (DLE max, as ZephCore), 3 each way.
const SDC_ACL_SIZE: u16 = 251;
const SDC_ACL_COUNT: u8 = 3;
/// Default BLE TX power (ZephCore `BLE_TX_POWER`).
pub const BLE_TX_POWER_DBM: i8 = 8;

/// Brings MPSL up with one timeslot session (the flash bridge's). `lfxo_ppm` is the LFXO accuracy
/// given to MPSL (`BoardSpec::lfxo_ppm`; the nRF52 boards use 50, Zephyr's
/// `CLOCK_CONTROL_NRF_K32SRC_50PPM` default).
///
/// # Errors
///
/// The MPSL error if `mpsl_init` or the timeslot setup fails.
pub fn init(
    parts: MpslParts,
    lfxo_ppm: u16,
) -> Result<&'static MultiprotocolServiceLayer<'static>, mpsl::Error> {
    static MPSL: StaticCell<MultiprotocolServiceLayer<'static>> = StaticCell::new();
    static SESSION_MEM: StaticCell<mpsl::SessionMem<1>> = StaticCell::new();

    let p = mpsl::Peripherals::new(
        parts.rtc0,
        parts.timer0,
        parts.temp,
        parts.ppi_ch19,
        parts.ppi_ch30,
        parts.ppi_ch31,
    );
    let lfclk = mpsl::raw::mpsl_clock_lfclk_cfg_t {
        source: mpsl::raw::MPSL_CLOCK_LF_SRC_XTAL as u8,
        rc_ctiv: 0,
        rc_temp_ctiv: 0,
        accuracy_ppm: lfxo_ppm,
        skip_wait_lfclk_started: false,
    };
    let m = MultiprotocolServiceLayer::with_timeslots(
        p,
        Irqs,
        lfclk,
        SESSION_MEM.init(mpsl::SessionMem::new()),
    )?;
    crate::chip::temp::mpsl_is_up();
    Ok(&*MPSL.init(m))
}

/// MPSL's low-priority processing (the thread-mode half of the library). Never returns.
#[embassy_executor::task]
pub async fn mpsl_task(mpsl: &'static MultiprotocolServiceLayer<'static>) -> ! {
    mpsl.run().await
}

/// Requests the HFXO through MPSL and waits until it runs. Only one request may exist at a time:
/// [`crate::chip::hfxo::hfxo_task`] makes it, for USB (while VBUS is present) and the GPS UART; the
/// guard releases the oscillator when dropped.
///
/// # Errors
///
/// The MPSL error if the request or the wait fails.
pub async fn request_hfxo(
    mpsl: &'static MultiprotocolServiceLayer<'static>,
) -> Result<mpsl::Hfclk, mpsl::Error> {
    let guard = mpsl.request_hfclk().await?;
    mpsl::Hfclk::wait().await?;
    Ok(guard)
}

/// Builds the SoftDevice Controller: peripheral role, 1 connection, DLE, 2M PHY, LE privacy.
///
/// # Errors
///
/// The SDC error if the configuration or the memory is refused.
pub fn build_sdc(
    parts: SdcParts,
    rng: &'static mut SdcRng,
    mpsl: &'static MultiprotocolServiceLayer<'static>,
) -> Result<SoftdeviceController<'static>, sdc::Error> {
    static MEM: StaticCell<sdc::Mem<SDC_MEM_BYTES>> = StaticCell::new();

    let p = sdc::Peripherals::new(
        parts.ppi_ch17,
        parts.ppi_ch18,
        parts.ppi_ch20,
        parts.ppi_ch21,
        parts.ppi_ch22,
        parts.ppi_ch23,
        parts.ppi_ch24,
        parts.ppi_ch25,
        parts.ppi_ch26,
        parts.ppi_ch27,
        parts.ppi_ch28,
        parts.ppi_ch29,
    );
    let builder = sdc::Builder::new()?
        .support_adv()
        .support_peripheral()
        .support_dle_peripheral()
        .support_le_2m_phy()
        .support_phy_update_peripheral()
        // TrouBLE syncs bonded peers' IRKs into the controller resolving list and treats a
        // failed privacy HCI command as fatal for its runner; our own address stays the static
        // identity address (no local IRK is set).
        .support_le_privacy()
        .peripheral_count(1)?
        .buffer_cfg(SDC_ACL_SIZE, SDC_ACL_SIZE, SDC_ACL_COUNT, SDC_ACL_COUNT)?
        .default_tx_power(BLE_TX_POWER_DBM)?;
    log::info!(
        "sdc: {} bytes required, {SDC_MEM_BYTES} reserved",
        builder.required_memory()?
    );
    builder.build(p, rng, mpsl, MEM.init(sdc::Mem::new()))
}

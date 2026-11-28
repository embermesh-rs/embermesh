//! MPSL and SoftDevice Controller bring-up on the nRF54L15 (P7-DESIGN C2, C3; peripherals as
//! spike S10).
//!
//! MPSL runs in every build: it owns RADIO_0, TIMER10 and GRTC_3 at P0, GRTC compare channels
//! 7..11, TIMER20, TEMP and the PPI channels below, and manages the clocks and the RRAM timeslots.
//! The embassy time driver uses GRTC CC\[0\] (vendored embassy-nrf, D171); nothing in this
//! firmware routes a PPI event or task through CC\[0\]. The SoftDevice Controller is built only in
//! companion builds, with the same options as on the nRF52.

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
/// given to MPSL (`BoardSpec::lfxo_ppm`; ZephCore's XIAO nRF54L15 overlay says 20). MPSL asserts
/// that the CPU runs at 128 MHz (`irq::hal_config`).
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
        parts.grtc_ch7,
        parts.grtc_ch8,
        parts.grtc_ch9,
        parts.grtc_ch10,
        parts.grtc_ch11,
        parts.timer10,
        parts.timer20,
        parts.temp,
        parts.ppi10_ch0,
        parts.ppi20_ch1,
        parts.ppib11_ch0,
        parts.ppib21_ch0,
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
/// [`crate::chip::hfxo::hfxo_task`] makes it (on this chip nothing claims it yet: MPSL starts the
/// HFXO for the radio itself; the UART fallback of P7-DESIGN R7 would); the guard releases the
/// oscillator when dropped.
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
        parts.ppi00_ch1,
        parts.ppi00_ch3,
        parts.ppi10_ch1,
        parts.ppi10_ch2,
        parts.ppi10_ch3,
        parts.ppi10_ch4,
        parts.ppi10_ch5,
        parts.ppi10_ch6,
        parts.ppi10_ch7,
        parts.ppi10_ch8,
        parts.ppi10_ch9,
        parts.ppi10_ch10,
        parts.ppi10_ch11,
        parts.ppib00_ch1,
        parts.ppib00_ch2,
        parts.ppib00_ch3,
        parts.ppib10_ch1,
        parts.ppib10_ch2,
        parts.ppib10_ch3,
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

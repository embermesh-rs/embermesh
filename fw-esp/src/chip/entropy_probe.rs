//! Dev builds (`dev-stats`) only: reads the TRNG's entropy setup back from the hardware and logs
//! it, so a long run shows whether the radio stack (the BLE controller's PHY bring-up and
//! calibration) ever touches the registers that `rng` checks before and after every block.
//!
//! The same registers as `rng`'s own read-back: `APB_CTRL.WIFI_CLK_EN`,
//! `RTC_CNTL.CLK_CONF.DIG_CLK8M_EN`, `SENS.SAR_POWER_XPD_SAR.FORCE_XPD_SAR`,
//! `APB_SARADC.CTRL2.TIMER_EN` and analog I2C register 7 of the SAR ADC block. Reads only.

use core::sync::atomic::{AtomicU32, Ordering};

use embassy_sync::blocking_mutex::CriticalSectionMutex;
use esp_hal::peripherals::{APB_CTRL, APB_SARADC, LPWR, SENS};
use log::{info, warn};

/// The SAR ADC's analog I2C block, its host id, and the test-input register.
const I2C_SAR_ADC: u8 = 0x69;
const I2C_SAR_ADC_HOSTID: u8 = 1;
const SAR_TEST_REG: u8 = 7;

#[allow(unsafe_code)] // The ROM's analog I2C read (esp-hal and `rng` declare the same routine).
unsafe extern "C" {
    /// ROM: reads register `reg_add` of analog I2C block `block`.
    fn esp_rom_regi2c_read(block: u8, block_hostid: u8, reg_add: u8) -> u8;
}

/// The packed read-back of the last [`log`] call (0 before the first), to report changes.
static LAST: AtomicU32 = AtomicU32::new(0);
/// `WIFI_CLK_EN` of the last [`log`] call.
static LAST_CLK: AtomicU32 = AtomicU32::new(0);

/// Reads the setup: `(WIFI_CLK_EN, packed)` with `packed` = SAR test register (bits 7..0),
/// `FORCE_XPD_SAR` (9..8), `DIG_CLK8M_EN` (10), `TIMER_EN` (11), and bit 31 always set.
#[allow(unsafe_code)] // ROM call, see the SAFETY comment.
fn read() -> (u32, u32) {
    CriticalSectionMutex::new(()).lock(|_| {
        // SAFETY: the ROM routine esp-hal uses, on the SAR ADC block and one of its registers; it
        // only reads, and the critical section keeps the other users of the analog I2C bus (the
        // temperature reading, `rng`'s own read-back) from interleaving.
        let sar = unsafe { esp_rom_regi2c_read(I2C_SAR_ADC, I2C_SAR_ADC_HOSTID, SAR_TEST_REG) };
        let clk = APB_CTRL::regs().wifi_clk_en().read().bits();
        let clk8m = LPWR::regs().clk_conf().read().dig_clk8m_en().bit_is_set();
        let xpd = SENS::regs()
            .sar_power_xpd_sar()
            .read()
            .force_xpd_sar()
            .bits();
        let timer = APB_SARADC::regs().ctrl2().read().timer_en().bit_is_set();
        let packed = u32::from(sar)
            | (u32::from(xpd) & 3) << 8
            | u32::from(clk8m) << 10
            | u32::from(timer) << 11
            | 1 << 31;
        (clk, packed)
    })
}

/// Logs the entropy setup at `when`, and which bits changed since the last call.
pub fn log(when: &str) {
    let (clk, packed) = read();
    let last = LAST.swap(packed, Ordering::Relaxed);
    let last_clk = LAST_CLK.swap(clk, Ordering::Relaxed);
    info!(
        "entropy setup ({when}): wifi_clk_en={clk:#010x} sar_test={:#04x} force_xpd_sar={} \
         dig_clk8m_en={} saradc_timer_en={}",
        packed & 0xFF,
        (packed >> 8) & 3,
        (packed >> 10) & 1,
        (packed >> 11) & 1
    );
    if last != 0 && (last != packed || last_clk != clk) {
        warn!(
            "entropy setup changed ({when}): wifi_clk_en ^{:#010x}, packed ^{:#010x}",
            last_clk ^ clk,
            last ^ packed
        );
    }
}

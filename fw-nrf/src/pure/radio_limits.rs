//! Build-time radio limits that depend on the board: the default TX power and the widest
//! bandwidth the CLI and the prefs accept. Pure.

/// The default TX power before the board's cap: ZephCore's `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM`
/// when a board leaves it unset (the SX1262's maximum).
pub const DEFAULT_TX_POWER_DBM: i8 = 22;

/// The widest bandwidth, kHz, on an SX126x build (ZephCore's `ZC_RADIO_BW_MAX_KHZ`).
pub const BW_MAX_KHZ_SX126X: f32 = 500.0;

/// The widest bandwidth, kHz, on an LR2021 build (ZephCore's `ZC_RADIO_BW_MAX_KHZ`).
pub const BW_MAX_KHZ_LR2021: f32 = 1000.0;

/// The TX power a node starts with: [`DEFAULT_TX_POWER_DBM`], or the board's cap if that is
/// lower (the AB Labs LR2021 carrier: 17 dBm).
pub fn default_tx_power_dbm(max_power_dbm: i8) -> i8 {
    DEFAULT_TX_POWER_DBM.min(max_power_dbm)
}

/// The widest bandwidth the build accepts, kHz. On an LR2021 board it is
/// [`BW_MAX_KHZ_LR2021`], but only if the driver accepts that bandwidth (`driver_bw_hz`, its
/// table); otherwise, and on every other chip, [`BW_MAX_KHZ_SX126X`].
pub fn bw_max_khz(lr2021: bool, driver_bw_hz: impl IntoIterator<Item = u32>) -> f32 {
    // 1000 kHz exactly: the f32 constant is integral.
    const LR2021_MAX_HZ: u32 = 1_000_000;
    if lr2021 && driver_bw_hz.into_iter().any(|hz| hz == LR2021_MAX_HZ) {
        BW_MAX_KHZ_LR2021
    } else {
        BW_MAX_KHZ_SX126X
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_power_is_22_unless_the_board_caps_lower() {
        assert_eq!(default_tx_power_dbm(22), 22);
        assert_eq!(default_tx_power_dbm(30), 22);
        assert_eq!(default_tx_power_dbm(17), 17);
        assert_eq!(default_tx_power_dbm(i8::MIN), i8::MIN);
        assert_eq!(default_tx_power_dbm(i8::MAX), 22);
    }

    #[test]
    fn lr2021_gets_1000_khz_only_if_the_driver_has_it() {
        let lr = [
            31_250, 62_500, 125_000, 250_000, 500_000, 812_000, 1_000_000,
        ];
        assert_eq!(bw_max_khz(true, lr), 1000.0);
        assert_eq!(bw_max_khz(true, lr[..6].iter().copied()), 500.0);
        assert_eq!(bw_max_khz(true, []), 500.0);
    }

    #[test]
    fn other_chips_stay_at_500_khz() {
        assert_eq!(bw_max_khz(false, [1_000_000]), 500.0);
        assert_eq!(bw_max_khz(false, []), 500.0);
    }
}

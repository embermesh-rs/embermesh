//! Build-time radio limits that depend on the board: the default TX power and the widest
//! bandwidth the CLI and the prefs accept. Pure.

/// The default TX power before the board's cap: ZephCore's `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM`
/// when a board leaves it unset (the SX1262's maximum).
pub const DEFAULT_TX_POWER_DBM: i8 = 22;

/// The widest bandwidth, kHz, on an SX126x build (ZephCore's `ZC_RADIO_BW_MAX_KHZ`).
pub const BW_MAX_KHZ_SX126X: f32 = 500.0;

/// The widest bandwidth, kHz, on an LR2021 build (ZephCore's `ZC_RADIO_BW_MAX_KHZ`).
pub const BW_MAX_KHZ_LR2021: f32 = 1000.0;

/// The TX power a node starts with: the board's own default if it sets one (ZephCore's
/// `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` in a `board.conf`: the Heltec T096, whose FEM adds
/// gain, starts at 9 dBm), else [`DEFAULT_TX_POWER_DBM`]; never above the board's cap (the AB
/// Labs LR2021 carrier: 17 dBm).
pub fn default_tx_power_dbm(board_default_dbm: Option<i8>, max_power_dbm: i8) -> i8 {
    board_default_dbm
        .unwrap_or(DEFAULT_TX_POWER_DBM)
        .min(max_power_dbm)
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
        assert_eq!(default_tx_power_dbm(None, 22), 22);
        assert_eq!(default_tx_power_dbm(None, 30), 22);
        assert_eq!(default_tx_power_dbm(None, 17), 17);
        assert_eq!(default_tx_power_dbm(None, i8::MIN), i8::MIN);
        assert_eq!(default_tx_power_dbm(None, i8::MAX), 22);
    }

    #[test]
    fn a_board_default_wins_but_never_exceeds_the_cap() {
        // The Heltec T096: 9 dBm into its FEM, capped at 22.
        assert_eq!(default_tx_power_dbm(Some(9), 22), 9);
        // A board default above the cap is cut to the cap.
        assert_eq!(default_tx_power_dbm(Some(22), 17), 17);
        assert_eq!(default_tx_power_dbm(Some(i8::MAX), 22), 22);
        // Below the driver's floor it is passed on as it is (the driver refuses it).
        assert_eq!(default_tx_power_dbm(Some(-9), 22), -9);
        assert_eq!(default_tx_power_dbm(Some(i8::MIN), 22), i8::MIN);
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

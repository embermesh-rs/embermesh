//! The UARTE `BAUDRATE` register value for a baud rate (the bridge UART's `bridge.baud`).
//!
//! The UARTE runs the standard rates of the nRF52840 product specification (the UARTE's
//! "BAUDRATE" table; the legacy UART's values differ). A rate between two of them is rounded up
//! to the next one, as the nRF52 Arduino core upstream MeshCore builds with does (its
//! `Uart::begin`), so an upstream node and this one with the same `bridge.baud` run the same
//! line rate. The bridge CLI keeps `bridge.baud` between 9600 and 115200.

/// The standard rates and their UARTE register values, ascending. The firmware checks at
/// compile time that each value is the HAL's `uarte::Baudrate` constant
/// (`chip::bridge_uart`).
pub const TABLE: [(u32, u32); 18] = [
    (1_200, 0x0004_F000),
    (2_400, 0x0009_D000),
    (4_800, 0x0013_B000),
    (9_600, 0x0027_5000),
    (14_400, 0x003A_F000),
    (19_200, 0x004E_A000),
    (28_800, 0x0075_C000),
    (31_250, 0x0080_0000),
    (38_400, 0x009D_0000),
    (56_000, 0x00E5_0000),
    (57_600, 0x00EB_0000),
    (76_800, 0x013A_9000),
    (115_200, 0x01D6_0000),
    (230_400, 0x03B0_0000),
    (250_000, 0x0400_0000),
    (460_800, 0x0740_0000),
    (921_600, 0x0F00_0000),
    (1_000_000, 0x1000_0000),
];

/// The standard rate `baud` runs at and its `BAUDRATE` register value: the smallest standard rate
/// at or above `baud`, or 1 MBd above that.
pub fn baud_register(baud: u32) -> (u32, u32) {
    // `TABLE` is ascending: the first rate at or above `baud`.
    TABLE
        .iter()
        .copied()
        .find(|&(b, _)| b >= baud)
        .unwrap_or(TABLE[TABLE.len() - 1])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_rates_map_to_themselves() {
        assert_eq!(baud_register(9_600), (9_600, 0x0027_5000));
        assert_eq!(baud_register(57_600), (57_600, 0x00EB_0000));
        assert_eq!(baud_register(115_200), (115_200, 0x01D6_0000));
        for (b, reg) in TABLE {
            assert_eq!(baud_register(b), (b, reg));
        }
    }

    #[test]
    fn other_rates_round_up() {
        assert_eq!(baud_register(9_601).0, 14_400);
        assert_eq!(baud_register(100_000).0, 115_200);
        assert_eq!(baud_register(115_199).0, 115_200);
        assert_eq!(baud_register(0).0, 1_200);
    }

    #[test]
    fn rates_above_the_table_take_the_fastest() {
        assert_eq!(baud_register(1_000_001), (1_000_000, 0x1000_0000));
        assert_eq!(baud_register(u32::MAX).0, 1_000_000);
    }

    /// Each register value the bridge can use (up to 115200, the CLI's limit) gives its nominal
    /// rate within 0.5 % (rate = reg * 16 MHz / 2^32). The datasheet's faster values are up to
    /// 2 % off by this formula (460800: 0x0740_0000), and the bridge never uses them.
    #[test]
    fn register_values_give_the_nominal_rate() {
        for (b, reg) in TABLE.into_iter().filter(|&(b, _)| b <= 115_200) {
            let actual = (u64::from(reg) * 16_000_000) >> 32;
            let err = actual.abs_diff(u64::from(b)) * 1000;
            assert!(err <= u64::from(b) * 5, "{b}: {actual}");
        }
    }

    #[test]
    fn the_table_is_ascending() {
        assert!(TABLE.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1));
    }
}

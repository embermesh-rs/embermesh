//! The UARTE `BAUDRATE` register value for a baud rate (the bridge UART's `bridge.baud`).
//!
//! The UARTE runs the standard rates of the nRF52840 product specification (table "BAUDRATE").
//! A rate between two of them is rounded up to the next one, as upstream MeshCore's nRF52 core
//! (Adafruit `Uart::begin`) does, so an upstream node and this one with the same `bridge.baud`
//! run the same line rate. The bridge CLI keeps `bridge.baud` between 9600 and 115200.

/// The standard rates and their register values (nRF52840 product specification), ascending.
const TABLE: [(u32, u32); 18] = [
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

    #[test]
    fn the_table_is_ascending() {
        assert!(TABLE.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1));
    }
}

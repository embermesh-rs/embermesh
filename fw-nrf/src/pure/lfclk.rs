//! The 32.768 kHz sleep clock as MPSL is told of it. Pure.

/// How far off the LFXO may be, in ppm, on every board. MPSL and the SoftDevice Controller size
/// the receive window of each Bluetooth connection event from it; nothing else reads it. It is the
/// worst the Bluetooth specification allows, as ZephCore 1.19.2: crystals 100 to 280 ppm off
/// exist, and a window too narrow for one drops the link a few seconds after the app connected.
pub const LFXO_ACCURACY_PPM: u16 = 500;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sleep_clock_allows_for_the_worst_crystal() {
        assert_eq!(LFXO_ACCURACY_PPM, 500);
    }
}

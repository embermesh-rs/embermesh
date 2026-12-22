//! Off-grid mode (upstream "client repeat") decisions, `helpers/OffgridPolicy.h`.
//!
//! Pure functions over the prefs. The companion's `set repeat` and the device toggle go through
//! [`offgrid_set`]; `set radio` and `set freq` go through [`offgrid_freq_edited`].

use crate::prefs::NodePrefs;

/// The frequencies a companion may forward on, in kHz (lower and upper bound of each range).
pub const OFFGRID_FREQ_RANGES: [(u32, u32); 3] =
    [(433_000, 433_000), (869_495, 869_495), (918_000, 918_000)];

/// Top of the sub-GHz LoRa range; above it no off-grid frequency applies.
pub const OFFGRID_SUBGHZ_MAX_MHZ: f32 = 960.0;

/// What [`offgrid_set`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OffgridResult {
    /// Already in the requested state.
    Unchanged,
    /// The repeat flag changed, the frequency was kept.
    Set,
    /// The repeat flag and the frequency changed: reconfigure the radio.
    Retuned,
    /// Refused: no off-grid frequency for the current band.
    NoBand,
}

/// `offgridFreqKhz`: MHz rounded to kHz (0 for a non-positive value).
pub fn offgrid_freq_khz(mhz: f32) -> u32 {
    if mhz > 0.0 {
        // Saturating float-to-int cast, as the unsigned conversion of a positive float in C.
        (mhz * 1000.0 + 0.5) as u32
    } else {
        0
    }
}

/// `isOffgridFreqKhz`.
pub fn is_offgrid_freq_khz(khz: u32) -> bool {
    OFFGRID_FREQ_RANGES
        .iter()
        .any(|&(lo, hi)| khz >= lo && khz <= hi)
}

/// `isOffgridFreq`.
pub fn is_offgrid_freq(mhz: f32) -> bool {
    is_offgrid_freq_khz(offgrid_freq_khz(mhz))
}

/// The off-grid frequency (kHz) nearest to `mhz`; 0 above the sub-GHz range.
pub fn nearest_offgrid_freq_khz(mhz: f32) -> u32 {
    if !(mhz > 0.0 && mhz <= OFFGRID_SUBGHZ_MAX_MHZ) {
        return 0;
    }
    let khz = offgrid_freq_khz(mhz);
    let mut best = 0;
    let mut best_dist = u32::MAX;
    for &(lo, hi) in &OFFGRID_FREQ_RANGES {
        let c = khz.clamp(lo, hi);
        let dist = c.abs_diff(khz);
        if dist < best_dist {
            best_dist = dist;
            best = c;
        }
    }
    best
}

/// `offgridActive`: repeat is set and the node is on an off-grid frequency.
pub fn offgrid_active(p: &NodePrefs) -> bool {
    p.client_repeat != 0 && is_offgrid_freq(p.freq)
}

/// `offgridNormalize`: drops a repeat flag left on any other frequency, and the remembered home
/// frequency with it. True if the prefs changed.
pub fn offgrid_normalize(p: &mut NodePrefs) -> bool {
    if offgrid_active(p) {
        return false;
    }
    let changed = p.client_repeat != 0 || p.offgrid_home_freq != 0.0;
    p.client_repeat = 0;
    p.offgrid_home_freq = 0.0;
    changed
}

/// `offgridFreqEdited`: the frequency was set by the app or the CLI, so the remembered home
/// frequency goes.
pub fn offgrid_freq_edited(p: &mut NodePrefs) {
    p.offgrid_home_freq = 0.0;
    offgrid_normalize(p);
}

/// `offgridSet`: on moves to the nearest off-grid frequency and remembers the one left; off
/// returns to it. A node already on an off-grid frequency stays there both ways. BW, SF, CR and
/// TX power are never touched.
///
/// A repeat flag can be set off an off-grid frequency only while a refused preset is replaced by
/// the fallback (the boot keeps it then): the home frequency remembered with it still counts.
pub fn offgrid_set(p: &mut NodePrefs, on: bool) -> OffgridResult {
    if on {
        if offgrid_active(p) {
            return OffgridResult::Unchanged;
        }
        if is_offgrid_freq(p.freq) {
            p.client_repeat = 1;
            p.offgrid_home_freq = 0.0;
            return OffgridResult::Set;
        }
        let khz = nearest_offgrid_freq_khz(p.freq);
        if khz == 0 {
            return OffgridResult::NoBand;
        }
        if p.client_repeat == 0 {
            p.offgrid_home_freq = p.freq;
        }
        p.freq = khz as f32 / 1000.0;
        p.client_repeat = 1;
        return OffgridResult::Retuned;
    }
    let was_set = p.client_repeat != 0;
    let home = if was_set { p.offgrid_home_freq } else { 0.0 };
    p.client_repeat = 0;
    p.offgrid_home_freq = 0.0;
    if home != 0.0 {
        p.freq = home;
        return OffgridResult::Retuned;
    }
    if was_set {
        OffgridResult::Set
    } else {
        OffgridResult::Unchanged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs(freq: f32, repeat: u8, home: f32) -> NodePrefs {
        NodePrefs {
            freq,
            bw: 62.5,
            sf: 7,
            cr: 5,
            tx_power_dbm: 22,
            client_repeat: repeat,
            offgrid_home_freq: home,
            ..NodePrefs::default()
        }
    }

    /// UNIT-OFFGRID-001.
    #[test]
    fn unit_offgrid_001_freq_pick() {
        assert!(is_offgrid_freq(433.0) && is_offgrid_freq(869.495) && is_offgrid_freq(918.0));
        assert!(
            !is_offgrid_freq(869.618) && !is_offgrid_freq(869.494) && !is_offgrid_freq(910.525)
        );
        assert!(is_offgrid_freq_khz(869_495) && !is_offgrid_freq_khz(869_496));
        assert_eq!(nearest_offgrid_freq_khz(869.618), 869_495);
        assert_eq!(nearest_offgrid_freq_khz(868.1), 869_495);
        assert_eq!(nearest_offgrid_freq_khz(910.525), 918_000);
        assert_eq!(nearest_offgrid_freq_khz(927.875), 918_000);
        assert_eq!(nearest_offgrid_freq_khz(433.875), 433_000);
        assert_eq!(nearest_offgrid_freq_khz(150.0), 433_000);
        assert_eq!(nearest_offgrid_freq_khz(869.495), 869_495);
        assert_eq!(nearest_offgrid_freq_khz(2445.0), 0);
        assert_eq!(nearest_offgrid_freq_khz(0.0), 0);
    }

    /// UNIT-OFFGRID-002.
    #[test]
    fn unit_offgrid_002_toggle() {
        let mut p = prefs(869.618, 0, 0.0);
        assert!(!offgrid_active(&p));
        assert_eq!(offgrid_set(&mut p, true), OffgridResult::Retuned);
        assert!(offgrid_active(&p) && p.freq == 869.495 && p.offgrid_home_freq == 869.618);
        assert!(p.bw == 62.5 && p.sf == 7 && p.cr == 5 && p.tx_power_dbm == 22);
        assert_eq!(offgrid_set(&mut p, true), OffgridResult::Unchanged);
        assert_eq!(offgrid_set(&mut p, false), OffgridResult::Retuned);
        assert!(!offgrid_active(&p) && p.freq == 869.618);
        assert!(p.offgrid_home_freq == 0.0 && p.client_repeat == 0);
        assert_eq!(offgrid_set(&mut p, false), OffgridResult::Unchanged);

        let mut p = prefs(918.0, 0, 0.0);
        assert_eq!(offgrid_set(&mut p, true), OffgridResult::Set);
        assert!(offgrid_active(&p) && p.freq == 918.0 && p.offgrid_home_freq == 0.0);
        assert_eq!(offgrid_set(&mut p, false), OffgridResult::Set);
        assert!(!offgrid_active(&p) && p.freq == 918.0);

        let mut p = prefs(2445.0, 0, 0.0);
        assert_eq!(offgrid_set(&mut p, true), OffgridResult::NoBand);
        assert!(p.client_repeat == 0 && p.freq == 2445.0 && p.offgrid_home_freq == 0.0);
    }

    /// UNIT-OFFGRID-003.
    #[test]
    fn unit_offgrid_003_normalize() {
        let mut p = prefs(869.618, 1, 0.0);
        assert!(!offgrid_active(&p));
        assert!(offgrid_normalize(&mut p) && p.client_repeat == 0 && p.freq == 869.618);
        assert!(!offgrid_normalize(&mut p));
        let mut p = prefs(869.495, 1, 869.618);
        assert!(!offgrid_normalize(&mut p) && offgrid_active(&p) && p.offgrid_home_freq == 869.618);
        let mut p = prefs(869.495, 0, 869.618);
        offgrid_freq_edited(&mut p);
        assert!(p.offgrid_home_freq == 0.0 && p.freq == 869.495 && p.client_repeat == 0);
        let mut p = prefs(433.0, 1, 869.618);
        offgrid_freq_edited(&mut p);
        assert!(offgrid_active(&p) && p.offgrid_home_freq == 0.0);
        assert_eq!(offgrid_set(&mut p, false), OffgridResult::Set);
        assert_eq!(p.freq, 433.0);
        let mut p = prefs(868.0, 1, 869.618);
        offgrid_freq_edited(&mut p);
        assert!(p.client_repeat == 0 && p.offgrid_home_freq == 0.0 && p.freq == 868.0);
    }

    /// A flag kept beside a fallback frequency keeps its home, on and off.
    #[test]
    fn a_kept_flag_keeps_its_home() {
        let mut p = prefs(869.618, 1, 915.0);
        assert_eq!(offgrid_set(&mut p, true), OffgridResult::Retuned);
        assert!(p.freq == 869.495 && p.offgrid_home_freq == 915.0);
        let mut p = prefs(869.618, 1, 915.0);
        assert_eq!(offgrid_set(&mut p, false), OffgridResult::Retuned);
        assert!(p.freq == 915.0 && p.offgrid_home_freq == 0.0 && p.client_repeat == 0);
    }
}

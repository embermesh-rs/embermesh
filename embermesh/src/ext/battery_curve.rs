//! Battery open-circuit-voltage curve lookup (`helpers/battery_curve.c`).

/// Generic single-cell LiPo OCV curve, 21 points at 5 % steps (index 0 = 100 %).
pub const OCV_GENERIC: [u16; 21] = [
    4190, 4120, 4050, 4020, 3990, 3940, 3890, 3845, 3800, 3760, 3720, 3675, 3630, 3580, 3530, 3475,
    3420, 3360, 3300, 3200, 3100,
];

/// A descending OCV table: first entry is 100 %, last is 0 %, evenly spaced in percent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatteryCurve<'a> {
    /// Per-cell millivolts, descending.
    pub ocv_mv: &'a [u16],
    /// Cells in series (1 for single-cell packs).
    pub num_cells: u8,
}

/// The default single-cell curve.
pub const BATTERY_CURVE_DEFAULT: BatteryCurve<'static> = BatteryCurve {
    ocv_mv: &OCV_GENERIC,
    num_cells: 1,
};

impl Default for BatteryCurve<'static> {
    fn default() -> Self {
        BATTERY_CURVE_DEFAULT
    }
}

impl BatteryCurve<'_> {
    /// Charge 0-100 % for a pack reading of `mv`. 0 for `mv == 0` (no battery / ADC absent) and
    /// for a degenerate table (fewer than two points, zero cells).
    pub fn percent(&self, mv: u16) -> u8 {
        let t = self.ocv_mv;
        let n = t.len();
        if mv == 0 || n < 2 || self.num_cells == 0 {
            return 0;
        }
        let cell_mv = mv / u16::from(self.num_cells);
        if cell_mv >= t[0] {
            return 100;
        }
        if cell_mv <= t[n - 1] {
            return 0;
        }
        let span = (n - 1) as u32;
        let seg_pct = 100 / span;
        for i in 1..n {
            if cell_mv >= t[i] {
                let pct_low = 100 - (i as u32) * 100 / span;
                let num = u32::from(cell_mv - t[i]) * seg_pct;
                let den = u32::from(t[i - 1].saturating_sub(t[i]));
                // A non-descending table gives den == 0; report the segment floor.
                let frac = num.checked_div(den).unwrap_or(0);
                return (pct_low + frac).min(100) as u8;
            }
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// UNIT-BATTERY-001.
    #[test]
    fn unit_battery_001_endpoints_interpolation_multicell_monotonic() {
        let d = BATTERY_CURVE_DEFAULT;
        assert_eq!(d.percent(0), 0);
        assert_eq!(d.percent(3100), 0);
        assert_eq!(d.percent(4190), 100);
        assert_eq!(d.percent(3720), 50);
        let points = [4200u16, 3600, 3000];
        let two = BatteryCurve {
            ocv_mv: &points,
            num_cells: 2,
        };
        assert_eq!(two.percent(7800), 75);
        assert_eq!(two.percent(6600), 25);
        let mut previous = 0;
        for mv in 0..=u16::MAX {
            let p = d.percent(mv);
            assert!(p >= previous && p <= 100);
            previous = p;
        }
    }

    #[test]
    fn degenerate_tables_do_not_panic() {
        assert_eq!(
            BatteryCurve {
                ocv_mv: &[],
                num_cells: 1
            }
            .percent(4000),
            0
        );
        assert_eq!(
            BatteryCurve {
                ocv_mv: &[4000],
                num_cells: 1
            }
            .percent(4000),
            0
        );
        assert_eq!(
            BatteryCurve {
                ocv_mv: &OCV_GENERIC,
                num_cells: 0
            }
            .percent(4000),
            0
        );
        let flat = [4000u16, 4000, 3000];
        let c = BatteryCurve {
            ocv_mv: &flat,
            num_cells: 1,
        };
        assert_eq!(c.percent(3999), 49);
        let rising = [3000u16, 4000, 3000];
        let _ = BatteryCurve {
            ocv_mv: &rising,
            num_cells: 1,
        }
        .percent(3500);
    }
}

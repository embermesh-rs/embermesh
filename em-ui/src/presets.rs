//! The radio presets the Settings page offers: the MeshCore community's suggested regional
//! settings (the list the MeshCore app shows, from its config service; read 2026-12-08), without
//! the entries it marks deprecated. Only these can be picked on the device: there is no free-form
//! frequency entry. A node may still run anything its CLI or the phone app set; the page then
//! shows "Custom".
//!
//! Some app entries also carry a path hash size; that is a separate setting (`set path.hash.mode`)
//! and is not changed from here.

use crate::model::{Name, RadioParams};

/// One regional preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preset {
    /// Name as the MeshCore app shows it.
    pub name: &'static str,
    /// The radio settings.
    pub radio: RadioParams,
}

const fn p(name: &'static str, freq_khz: u32, bw_hz: u32, sf: u8, cr: u8) -> Preset {
    Preset {
        name,
        radio: RadioParams {
            freq_khz,
            bw_hz,
            sf,
            cr,
        },
    }
}

/// Every preset, in the app's order.
pub const PRESETS: [Preset; 25] = [
    p("Australia", 915_800, 250_000, 10, 5),
    p("Australia (Narrow)", 916_575, 62_500, 7, 7),
    p("Australia (Mid)", 915_075, 125_000, 9, 5),
    p("Australia: SA, WA", 923_125, 62_500, 8, 8),
    p("Australia: QLD", 923_125, 62_500, 8, 5),
    p("Brazil", 923_125, 62_500, 8, 8),
    p("Canada", 910_525, 62_500, 7, 5),
    p("Costa Rica", 910_525, 125_000, 11, 5),
    p("EU/UK (Narrow)", 869_618, 62_500, 8, 8),
    p("Czech Republic (Narrow)", 869_432, 62_500, 7, 5),
    p("EU 433MHz (Long Range)", 433_650, 250_000, 11, 5),
    p("EU 433MHz (Narrow)", 433_650, 62_500, 8, 8),
    p("Hungary", 869_618, 62_500, 7, 5),
    p("Netherlands", 869_618, 62_500, 7, 5),
    p("Netherlands (Limburg)", 869_618, 62_500, 8, 8),
    p("New Zealand (Narrow)", 917_375, 62_500, 7, 5),
    p("New Zealand (Gisborne)", 917_375, 250_000, 11, 5),
    p("Portugal 433", 433_375, 62_500, 9, 6),
    p("Portugal 868", 869_618, 62_500, 7, 6),
    p("Slovakia", 869_618, 62_500, 7, 5),
    p("Switzerland", 869_618, 62_500, 8, 8),
    p("Thailand", 921_000, 62_500, 7, 5),
    p("USA", 910_525, 62_500, 7, 5),
    p("USA - Southern California", 927_875, 62_500, 7, 5),
    p("Vietnam (Narrow)", 920_250, 62_500, 8, 5),
];

/// The first preset whose settings are exactly `r`.
pub fn find(r: &RadioParams) -> Option<usize> {
    PRESETS.iter().position(|p| p.radio == *r)
}

/// The name for settings `r`: the preset's, or, where several regions share the settings, their
/// names joined (`Canada / USA`), or the first with a count when that does not fit
/// (`EU/UK (Narrow) +2`). `None` for settings no preset has.
pub fn label(r: &RadioParams) -> Option<Name> {
    let mut it = PRESETS.iter().filter(|p| p.radio == *r);
    let first = it.next()?;
    let mut out = Name::new();
    let _ = out.push_str(first.name);
    let rest = it.clone().count();
    let mut joined = out.clone();
    if it.all(|p| joined.push_str(" / ").is_ok() && joined.push_str(p.name).is_ok()) {
        return Some(joined);
    }
    let _ = core::fmt::Write::write_fmt(&mut out, format_args!(" +{rest}"));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_are_plausible_lora_settings() {
        for p in &PRESETS {
            let r = p.radio;
            assert!((150_000..=2_500_000).contains(&r.freq_khz), "{}", p.name);
            assert!([62_500, 125_000, 250_000].contains(&r.bw_hz), "{}", p.name);
            assert!((5..=12).contains(&r.sf), "{}", p.name);
            assert!((5..=8).contains(&r.cr), "{}", p.name);
            assert!(p.name.len() <= crate::model::NAME_MAX, "{}", p.name);
        }
    }

    #[test]
    fn find_names_the_first_match() {
        let usa = RadioParams {
            freq_khz: 910_525,
            bw_hz: 62_500,
            sf: 7,
            cr: 5,
        };
        assert_eq!(find(&usa).map(|i| PRESETS[i].name), Some("Canada"));
        let lab = RadioParams {
            freq_khz: 906_000,
            bw_hz: 500_000,
            sf: 11,
            cr: 5,
        };
        assert_eq!(find(&lab), None);
        assert_eq!(label(&lab), None);
        assert_eq!(label(&usa).as_deref(), Some("Canada / USA"));
        let eu = PRESETS[find_name("Switzerland")].radio;
        assert_eq!(label(&eu).as_deref(), Some("EU/UK (Narrow) +2"));
        let au = PRESETS[find_name("Australia")].radio;
        assert_eq!(label(&au).as_deref(), Some("Australia"));
    }

    fn find_name(n: &str) -> usize {
        PRESETS
            .iter()
            .position(|p| p.name == n)
            .expect("a preset of that name")
    }
}

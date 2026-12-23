//! Settings an extension puts in effect in place of the owner's, without changing the saved ones.

use crate::prefs::{FLOOD_ADVERT_GAP_MAX_MIN, LOOP_DETECT_STRICT};

/// Highest hop limit `set flood.max`, `set flood.max.unscoped` and `set flood.max.advert` take.
const FLOOD_MAX_HOPS: u16 = 64;
/// Non-zero range of `set flood.advert.interval`, in hours.
const FLOOD_ADVERT_HOURS: core::ops::RangeInclusive<u16> = 3..=168;
/// Non-zero range of `set advert.interval`, in minutes.
const ADVERT_MINUTES: core::ops::RangeInclusive<u16> = 60..=240;

/// A setting an extension may override. Units and ranges are those of the CLI `set` command
/// named with each key; 0 means the same as there.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayKey {
    /// `flood.rate`: floods a minute from one source, 0 to 255 (0: no limit).
    FloodRate,
    /// `flood.advert.gap`: minutes, 0 to 1440 (0: off).
    FloodAdvertGap,
    /// `flood.max`: hops, 0 to 64.
    FloodMax,
    /// `flood.max.unscoped`: hops, 0 to 64.
    FloodMaxUnscoped,
    /// `flood.max.advert`: hops, 0 to 64.
    FloodMaxAdvert,
    /// `loop.detect`: 0 off, 1 minimal, 2 moderate, 3 strict.
    LoopDetect,
    /// `flood.advert.interval`: hours, 0 (off) or 3 to 168.
    FloodAdvertInterval,
    /// `advert.interval`: minutes, 0 (off) or 60 to 240. Kept in steps of 2 minutes: an odd
    /// value counts as the even one below it, as with the CLI.
    AdvertInterval,
}

impl OverlayKey {
    /// Every key.
    pub const ALL: [Self; 8] = [
        Self::FloodRate,
        Self::FloodAdvertGap,
        Self::FloodMax,
        Self::FloodMaxUnscoped,
        Self::FloodMaxAdvert,
        Self::LoopDetect,
        Self::FloodAdvertInterval,
        Self::AdvertInterval,
    ];

    const fn index(self) -> usize {
        self as usize
    }

    const fn bit(self) -> u8 {
        1 << self as u8
    }

    /// The value as it takes effect, or `None` if the CLI would refuse it.
    fn accept(self, v: u16) -> Option<u16> {
        let ok = match self {
            Self::FloodRate => v <= u16::from(u8::MAX),
            Self::FloodAdvertGap => v <= FLOOD_ADVERT_GAP_MAX_MIN,
            Self::FloodMax | Self::FloodMaxUnscoped | Self::FloodMaxAdvert => v <= FLOOD_MAX_HOPS,
            Self::LoopDetect => v <= u16::from(LOOP_DETECT_STRICT),
            Self::FloodAdvertInterval => v == 0 || FLOOD_ADVERT_HOURS.contains(&v),
            Self::AdvertInterval => v == 0 || ADVERT_MINUTES.contains(&v),
        };
        let v = if self == Self::AdvertInterval {
            v & !1
        } else {
            v
        };
        ok.then_some(v)
    }
}

/// The value is outside the range of the CLI `set` command of its key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfRange;

impl core::fmt::Display for OutOfRange {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("value out of range")
    }
}

impl core::error::Error for OutOfRange {}

/// The overridden settings. All bytes are zero when nothing is overridden, so it can sit in
/// zeroed static memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrefsOverlay {
    /// Bit `k` is set when key `k` is overridden.
    mask: u8,
    /// 0 for a key that is not overridden.
    values: [u16; OverlayKey::ALL.len()],
}

impl PrefsOverlay {
    /// Nothing overridden: the owner's settings are in effect.
    pub const EMPTY: Self = Self {
        mask: 0,
        values: [0; OverlayKey::ALL.len()],
    };

    /// Overrides `k` with `v`.
    ///
    /// # Errors
    ///
    /// [`OutOfRange`] if the CLI would refuse `v`; the key keeps what it had.
    pub fn set(&mut self, k: OverlayKey, v: u16) -> Result<(), OutOfRange> {
        self.values[k.index()] = k.accept(v).ok_or(OutOfRange)?;
        self.mask |= k.bit();
        Ok(())
    }

    /// Puts the owner's value of `k` back in effect.
    pub fn clear(&mut self, k: OverlayKey) {
        self.values[k.index()] = 0;
        self.mask &= !k.bit();
    }

    /// The value that overrides `k`, or `None` when the owner's is in effect.
    pub fn get(&self, k: OverlayKey) -> Option<u16> {
        (self.mask & k.bit() != 0).then_some(self.values[k.index()])
    }

    /// Whether nothing is overridden.
    pub const fn is_empty(&self) -> bool {
        self.mask == 0
    }
}

#[cfg(test)]
mod tests {
    use std::format;
    use std::string::{String, ToString};

    use meshcore::identity::LocalIdentity;
    use meshcore::time::{ClockError, TimeSource};

    use super::*;
    use crate::cli::{self, CliCaps, CliHost};
    use crate::prefs::NodePrefs;

    /// The least host the CLI needs for a prefs command.
    struct Host {
        caps: CliCaps,
        prefs: NodePrefs,
        id: LocalIdentity,
    }

    impl CliHost for Host {
        fn caps(&self) -> &CliCaps {
            &self.caps
        }
        fn prefs(&self) -> &NodePrefs {
            &self.prefs
        }
        fn prefs_mut(&mut self) -> &mut NodePrefs {
            &mut self.prefs
        }
        fn firmware_version(&self) -> &str {
            ""
        }
        fn build_date(&self) -> &str {
            ""
        }
        fn manufacturer_name(&self) -> &str {
            ""
        }
        fn identity(&self) -> &LocalIdentity {
            &self.id
        }
        fn stage_identity(&mut self, _id: LocalIdentity) {}
        fn clock_now(&self) -> u32 {
            0
        }
        fn clock_set(&mut self, _secs: u32, _src: TimeSource) -> Result<(), ClockError> {
            Ok(())
        }
        fn build_epoch(&self) -> u32 {
            0
        }
        fn battery_mv(&mut self) -> u16 {
            0
        }
        fn clear_stats(&mut self) {}
    }

    fn run(h: &mut Host, line: &str) -> String {
        let mut r = heapless::String::<160>::new();
        cli::handle(line, 0, &mut r, h);
        r.as_str().to_string()
    }

    fn cli_name(k: OverlayKey) -> &'static str {
        match k {
            OverlayKey::FloodRate => "flood.rate",
            OverlayKey::FloodAdvertGap => "flood.advert.gap",
            OverlayKey::FloodMax => "flood.max",
            OverlayKey::FloodMaxUnscoped => "flood.max.unscoped",
            OverlayKey::FloodMaxAdvert => "flood.max.advert",
            OverlayKey::LoopDetect => "loop.detect",
            OverlayKey::FloodAdvertInterval => "flood.advert.interval",
            OverlayKey::AdvertInterval => "advert.interval",
        }
    }

    /// Every value up to past the highest limit, and the top of the range: the overlay takes a
    /// value exactly when the CLI does, and `get` shows the same number for both.
    #[test]
    fn ranges_and_units_are_those_of_the_cli() {
        let caps = CliCaps::repeater();
        let prefs = NodePrefs::repeater(&caps.build);
        let mut h = Host {
            caps,
            prefs,
            id: LocalIdentity::from_seed(&[7; 32]),
        };
        let words = ["off", "minimal", "moderate", "strict"];
        for k in OverlayKey::ALL {
            let name = cli_name(k);
            let mut o = PrefsOverlay::EMPTY;
            let mut taken = 0;
            for v in (0..=2000).chain([32_767, 32_768, 65_534, 65_535]) {
                let arg = match k {
                    OverlayKey::LoopDetect => words
                        .get(usize::from(v))
                        .map_or_else(|| v.to_string(), ToString::to_string),
                    _ => v.to_string(),
                };
                let ok = run(&mut h, &format!("set {name} {arg}")) == "OK";
                let before = o;
                assert_eq!(o.set(k, v).is_ok(), ok, "{name} {v}");
                if !ok {
                    assert_eq!(o, before, "{name} {v}: a refused value changes nothing");
                    continue;
                }
                taken += 1;
                let got = o.get(k).unwrap();
                let shown = match k {
                    OverlayKey::LoopDetect => words[usize::from(got)].to_string(),
                    OverlayKey::FloodRate | OverlayKey::FloodAdvertGap if got == 0 => "off".into(),
                    _ => got.to_string(),
                };
                assert_eq!(run(&mut h, &format!("get {name}")), format!("> {shown}"));
            }
            assert!(taken > 1, "{name}: the CLI took some values");
        }
    }

    #[test]
    fn keys_are_independent_and_clearing_all_gives_the_empty_overlay() {
        let mut o = PrefsOverlay::EMPTY;
        for (i, k) in OverlayKey::ALL.into_iter().enumerate() {
            assert_eq!(k.index(), i);
            assert_eq!(o.get(k), None);
            // 0 is a value of its own, not "no override".
            o.set(k, 0).unwrap();
            assert_eq!(o.get(k), Some(0));
        }
        o.set(OverlayKey::FloodMax, 5).unwrap();
        assert_eq!(o.get(OverlayKey::FloodMaxUnscoped), Some(0));
        assert_eq!(o.set(OverlayKey::FloodMax, 65), Err(OutOfRange));
        assert_eq!(o.get(OverlayKey::FloodMax), Some(5));
        assert!(!o.is_empty());
        for k in OverlayKey::ALL {
            o.clear(k);
        }
        assert_eq!(o, PrefsOverlay::EMPTY);
        assert!(o.is_empty());
    }

    #[test]
    fn the_empty_overlay_is_all_zero() {
        assert_eq!(
            (PrefsOverlay::EMPTY.mask, PrefsOverlay::EMPTY.values),
            (0, [0; 8])
        );
        assert_eq!(PrefsOverlay::default(), PrefsOverlay::EMPTY);
        assert_eq!(size_of::<PrefsOverlay>(), 18);
    }
}

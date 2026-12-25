//! Notes as samples: what the sound driver (`tdeck::sound`) puts into its buffer, and how often the
//! hardware reads it.
//!
//! The buffer holds one block of a few whole waves ([`BLOCK_MIN`] to [`BLOCK_MAX`] frames). A tone
//! is a chain of reads of that same block, and the last one stops after a whole wave ([`Tone::chain`]).
//! So a tone of any length needs one small block, begins and ends at the zero line, and has an end.

use em_ui::app::app_api::{NOTES_MAX, Note};

/// Frames per second. A frame is one sample for the left and the same for the right.
///
/// The I2S clock of `MCLK_PER_FRAME` times this comes from `I2S_SOURCE_HZ` through a divider of
/// exactly 40. At 16,000 it would be 39.0625, and on the device the fraction was lost after the first
/// tone, so that all later ones were too short and too high.
pub const RATE: u32 = 15_625;
/// The source of the I2S clock on the ESP32-S3 in esp-hal, Hz.
const I2S_SOURCE_HZ: u32 = 160_000_000;
/// The I2S clocks in a frame of two 16-bit samples in esp-hal.
const MCLK_PER_FRAME: u32 = 256;
const _: () = assert!(
    I2S_SOURCE_HZ.is_multiple_of(MCLK_PER_FRAME * RATE),
    "the I2S clock divider must be a whole number"
);
/// The fewest frames in the block.
pub const BLOCK_MIN: usize = 256;
/// The most frames in the block.
pub const BLOCK_MAX: usize = 512;
/// The lowest and the highest tone, Hz.
pub const HZ: core::ops::RangeInclusive<u16> = 100..=4_000;
/// The shortest and the longest note, ms.
pub const MS: core::ops::RangeInclusive<u16> = 10..=2_000;
/// The longest sequence, ms.
pub const TOTAL_MS: u32 = 10_000;

/// The most frames of a tone: the longest note and the half wave that rounding to whole waves can add.
const FRAMES_MAX: usize = (RATE as usize * *MS.end() as usize).div_ceil(1_000)
    + RATE as usize / *HZ.start() as usize / 2
    + 1;
/// The most reads of the block in one tone.
pub const CHAIN_MAX: usize = FRAMES_MAX.div_ceil(BLOCK_MIN);

/// How loud.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Level {
    /// Nothing is played.
    Off = 0,
    /// Quiet.
    #[default]
    Low = 1,
    /// In between.
    Medium = 2,
    /// Loud, with room before the samples would clip.
    High = 3,
}

impl Level {
    /// The level with this number.
    pub const fn from_number(n: u8) -> Option<Self> {
        match n {
            0 => Some(Self::Off),
            1 => Some(Self::Low),
            2 => Some(Self::Medium),
            3 => Some(Self::High),
            _ => None,
        }
    }

    /// The highest sample.
    pub const fn peak(self) -> i16 {
        match self {
            Self::Off => 0,
            Self::Low => 2_048,
            Self::Medium => 6_144,
            Self::High => 16_384,
        }
    }
}

/// Why a sequence is not played.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadNotes {
    /// It has no notes, or too many.
    Count,
    /// A tone is not in [`HZ`].
    Hz,
    /// A note is not in [`MS`].
    Ms,
    /// All of it is longer than [`TOTAL_MS`].
    Total,
}

/// Whether the driver plays this sequence.
pub fn check(notes: &[Note]) -> Result<(), BadNotes> {
    if notes.is_empty() || notes.len() > NOTES_MAX {
        return Err(BadNotes::Count);
    }
    let mut total = 0_u32;
    for note in notes {
        if note.hz != 0 && !HZ.contains(&note.hz) {
            return Err(BadNotes::Hz);
        }
        if !MS.contains(&note.ms) {
            return Err(BadNotes::Ms);
        }
        total = total
            .checked_add(u32::from(note.ms))
            .filter(|t| *t <= TOTAL_MS)
            .ok_or(BadNotes::Total)?;
    }
    Ok(())
}

/// A tone, as a block of whole waves and the number of frames to play.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tone {
    /// The frames of the block.
    block: u32,
    /// The waves in the block.
    waves: u32,
    /// The frames to play, close to a whole number of waves.
    frames: u32,
}

/// `a / b` to the nearest whole number.
fn rounded(a: u32, b: u32) -> Option<u32> {
    a.checked_add(b / 2)?.checked_div(b)
}

impl Tone {
    /// The tone of a note; `None` for a pause and for what [`check`] refuses.
    pub fn new(note: Note) -> Option<Self> {
        if !HZ.contains(&note.hz) || !MS.contains(&note.ms) {
            return None;
        }
        let hz = u32::from(note.hz);
        // The block whose whole waves come closest to the pitch: (frames, waves, how far off).
        let mut best: Option<(u32, u32, u32)> = None;
        for block in BLOCK_MIN as u32..=BLOCK_MAX as u32 {
            let want = hz.checked_mul(block)?;
            let waves = rounded(want, RATE)?.max(1);
            let off = waves.checked_mul(RATE)?.abs_diff(want);
            // Per frame: off / block < best_off / best_block.
            let better = match best {
                None => true,
                Some((b, _, best_off)) => off.checked_mul(b)? < best_off.checked_mul(block)?,
            };
            if better {
                best = Some((block, waves, off));
            }
        }
        let (block, waves, _) = best?;
        let want = rounded(RATE.checked_mul(u32::from(note.ms))?, 1_000)?;
        let all_waves = rounded(want.checked_mul(waves)?, block)?.max(1);
        let frames = rounded(all_waves.checked_mul(block)?, waves)?;
        Some(Self {
            block,
            waves,
            frames,
        })
    }

    /// The frames of the block, at most [`BLOCK_MAX`].
    pub fn block(&self) -> usize {
        self.block as usize
    }

    /// How many frames each read of the block takes, first to last: at most [`CHAIN_MAX`] reads, none
    /// of them empty.
    pub fn chain(&self) -> impl Iterator<Item = usize> + use<> {
        let (block, frames) = (self.block(), self.frames as usize);
        (0..frames)
            .step_by(block)
            .map(move |at| block.min(frames - at))
    }

    /// How long it sounds, µs, rounded up.
    pub fn micros(&self) -> u64 {
        (u64::from(self.frames) * 1_000_000).div_ceil(u64::from(RATE))
    }

    /// The samples of the block.
    pub fn samples(&self, level: Level) -> impl Iterator<Item = i16> + use<> {
        let (block, waves) = (self.block, self.waves);
        (0..block).map(move |i| {
            // `i * waves` is below 512 * 132, and the remainder below 512: no overflow.
            let phase = ((i * waves) % block) * 0x1_0000 / block;
            let at_peak = i32::from(sine(phase as u16)) * i32::from(level.peak());
            (at_peak / i32::from(i16::MAX)) as i16
        })
    }
}

/// When the hardware ended a tone, against its computed length. For the bench (`lua sound`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// When it should.
    InTime,
    /// More than [`EARLY_US`] before its length.
    Early,
    /// After the driver would have stopped it.
    Late,
    /// It was still playing at the last look.
    NotEnded,
    /// No look saw it playing, and they were close enough together to see it.
    NeverPlayed,
    /// Nobody looked for so long that it cannot be told.
    Unclear,
}

/// What the looks at a tone saw. All in µs since its start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    /// When it was last seen playing before it was idle.
    pub busy: Option<u64>,
    /// When it was first seen idle after it had played.
    pub idle: Option<u64>,
    /// The longest time without a look, from the start on.
    pub gap: u64,
}

/// A tone may end this long before its computed length, µs.
pub const EARLY_US: u64 = 1_000;
/// The longest between two looks that still tells what happened, µs.
const GAP_US: u64 = 1_500;

/// Judges a tone of `micros` that the driver would stop `margin` later; `look` is the time between two
/// looks. All in µs.
pub fn ending(micros: u64, margin: u64, look: u64, seen: Seen) -> Ending {
    let Some(busy) = seen.busy else {
        return if seen.gap > GAP_US {
            Ending::Unclear
        } else {
            Ending::NeverPlayed
        };
    };
    let Some(idle) = seen.idle else {
        return Ending::NotEnded;
    };
    let latest = micros.saturating_add(margin);
    if idle < micros.saturating_sub(EARLY_US) {
        Ending::Early
    } else if busy > latest {
        Ending::Late
    } else if idle.saturating_sub(busy) > GAP_US {
        Ending::Unclear
    } else if idle > latest.saturating_add(look) {
        Ending::Late
    } else {
        Ending::InTime
    }
}

/// The first quarter of a sine wave.
const QUARTER: [i16; 65] = {
    let mut table = [0; 65];
    let mut i = 0;
    while i < 65 {
        let x = core::f64::consts::FRAC_PI_2 * i as f64 / 64.0;
        // The Taylor series; the terms left out are below 1e-7.
        let (mut term, mut sum, mut n) = (x, x, 1.0);
        while n < 6.0 {
            term = -term * x * x / ((2.0 * n) * (2.0 * n + 1.0));
            sum += term;
            n += 1.0;
        }
        table[i] = (sum * i16::MAX as f64 + 0.5) as i16;
        i += 1;
    }
    table
};

/// The sine of `phase`, where 0x1_0000 is one wave.
fn sine(phase: u16) -> i16 {
    let within = phase & 0x3FFF;
    let at = if phase & 0x4000 == 0 {
        within
    } else {
        0x4000 - within
    };
    // `at` is at most 0x4000, the last entry, and has no rest there.
    let (i, rest) = (usize::from(at >> 8), i32::from(at & 0xFF));
    let low = i32::from(QUARTER[i]);
    let high = i32::from(QUARTER[(i + 1).min(64)]);
    let value = (low + (high - low) * rest / 256) as i16;
    if phase & 0x8000 == 0 { value } else { -value }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const LEVELS: [Level; 4] = [Level::Off, Level::Low, Level::Medium, Level::High];

    fn tone(hz: u16, ms: u16) -> Tone {
        Tone::new(Note { hz, ms }).expect("in range")
    }

    #[test]
    fn the_pitch_is_within_half_a_percent() {
        for hz in HZ {
            let t = tone(hz, 200);
            assert!((BLOCK_MIN..=BLOCK_MAX).contains(&t.block()), "{hz}");
            // The waves as they are in the samples, not as the tone says.
            let s: Vec<i16> = t.samples(Level::High).collect();
            assert_eq!(s.len(), t.block());
            let rising = (0..s.len())
                .filter(|&i| s[(i + s.len() - 1) % s.len()] <= 0 && s[i] > 0)
                .count();
            let is = rising as f64 * f64::from(RATE) / s.len() as f64;
            let off = (is / f64::from(hz) - 1.0).abs();
            assert!(off < 0.005, "{hz} Hz is {is}");
        }
    }

    #[test]
    fn the_length_is_right_to_half_a_wave() {
        for hz in HZ {
            for ms in [10, 11, 200, 1_999, 2_000] {
                let t = tone(hz, ms);
                let chain: Vec<usize> = t.chain().collect();
                let frames: usize = chain.iter().sum();
                assert_eq!(frames, t.frames as usize);
                let half = f64::from(RATE) / f64::from(hz) / 2.0;
                let off = (frames as f64 - f64::from(ms) * f64::from(RATE) / 1_000.0).abs();
                // The pitch may be off by up to 0.5 %, and the frames are whole.
                assert!(off <= half * 1.005 + 1.0, "{hz} Hz {ms} ms: {frames}");
                assert!(!chain.is_empty() && chain.len() <= CHAIN_MAX, "{hz} {ms}");
                assert!(chain.iter().all(|n| (1..=t.block()).contains(n)));
                let (_, whole) = chain.split_last().expect("not empty");
                assert!(whole.iter().all(|n| *n == t.block()));
            }
        }
    }

    #[test]
    fn known_lengths() {
        // 100 Hz has 156.25 frames in a wave, and a frame takes 64 us.
        let t = tone(100, 10);
        assert_eq!(t.chain().collect::<Vec<_>>(), [156]);
        assert_eq!(t.micros(), 9_984);
        let t = tone(1_000, 2_000);
        assert_eq!((t.block(), t.frames, t.micros()), (375, 31_250, 2_000_000));
        assert_eq!(t.chain().count(), 84);
        assert_eq!(CHAIN_MAX, 123);
        // The longest there is: the last whole wave may end after the 2000 ms.
        let most = HZ.map(|hz| tone(hz, 2_000).chain().count()).max();
        assert!(most.is_some_and(|n| n <= CHAIN_MAX));
    }

    #[test]
    fn a_tone_begins_and_ends_at_the_zero_line() {
        for hz in [100, 101, 440, 523, 997, 2_637] {
            for ms in [10, 333, 2_000] {
                let t = tone(hz, ms);
                let s: Vec<i16> = t.samples(Level::High).collect();
                assert_eq!(s[0], 0);
                let last = t.chain().last().expect("not empty");
                // The next sample would be zero, to within one step of the wave.
                let next = i32::from(s[last % t.block()]).abs();
                let step = f64::from(Level::High.peak()) * core::f64::consts::TAU * f64::from(hz)
                    / f64::from(RATE);
                assert!(f64::from(next) <= step, "{hz} Hz {ms} ms: {next}");
            }
        }
    }

    #[test]
    fn the_levels_differ_and_off_is_silent() {
        let peak = |l| tone(1_000, 100).samples(l).map(|s| s.unsigned_abs()).max();
        for l in LEVELS {
            // No sample need fall on the very top of a wave.
            let (is, top) = (peak(l).expect("not empty"), l.peak().unsigned_abs());
            assert!(is <= top && is >= top - top / 100, "{l:?}: {is}");
            assert_eq!(Level::from_number(l as u8), Some(l));
        }
        assert!(LEVELS.windows(2).all(|w| w[0].peak() < w[1].peak()));
        assert_eq!(Level::Off.peak(), 0);
        assert_eq!(Level::from_number(4), None);
        assert_eq!(Level::default(), Level::Low);
    }

    #[test]
    fn the_sine_is_a_sine() {
        for phase in 0..=u16::MAX {
            let x = f64::from(phase) / 65_536.0 * core::f64::consts::TAU;
            let off = f64::from(sine(phase)) - x.sin() * 32_767.0;
            assert!(off.abs() < 5.0, "{phase}: {off}");
        }
    }

    #[test]
    fn what_is_out_of_range_has_no_tone() {
        for (hz, ms) in [
            (0, 100),
            (99, 100),
            (4_001, 100),
            (u16::MAX, u16::MAX),
            (440, 0),
            (440, 9),
            (440, 2_001),
        ] {
            assert_eq!(Tone::new(Note { hz, ms }), None, "{hz} {ms}");
        }
    }

    #[test]
    fn an_end_counts_only_at_its_time() {
        let seen = |busy, idle| Seen {
            busy: Some(busy),
            idle: Some(idle),
            gap: 0,
        };
        let at = |busy, idle| ending(2_000_000, 3_000, 500, seen(busy, idle));
        assert_eq!(at(1_999_900, 2_000_400), Ending::InTime);
        assert_eq!(at(1_998_600, 1_999_000), Ending::InTime);
        assert_eq!(at(2_003_000, 2_003_500), Ending::InTime);
        // It stopped after its first block.
        assert_eq!(at(15_600, 16_100), Ending::Early);
        assert_eq!(at(1_998_500, 1_998_999), Ending::Early);
        // The driver would have cut it off.
        assert_eq!(at(2_003_001, 2_003_400), Ending::Late);
        assert_eq!(at(2_002_900, 2_003_501), Ending::Late);
        assert_eq!(at(2_049_500, 2_050_000), Ending::Late);
        // It ended somewhere in a long time without a look.
        assert_eq!(at(16_000, 2_000_100), Ending::Unclear);
        assert_eq!(at(1_999_000, 2_050_000), Ending::Unclear);
        // Without time between the looks, as with a held-up main thread.
        assert_eq!(
            ending(10_000, 3_000, 0, seen(12_999, 13_000)),
            Ending::InTime
        );
        assert_eq!(ending(10_000, 3_000, 0, seen(13_000, 13_001)), Ending::Late);
        assert_eq!(ending(0, 0, 0, seen(0, 0)), Ending::InTime);
        assert_eq!(ending(u64::MAX, 1, 1, seen(0, u64::MAX)), Ending::Unclear);
    }

    #[test]
    fn a_tone_without_a_beginning_or_an_end() {
        let at = |busy, gap| {
            let idle = None;
            ending(200_000, 3_000, 500, Seen { busy, idle, gap })
        };
        assert_eq!(at(Some(303_000), 600), Ending::NotEnded);
        assert_eq!(at(None, 600), Ending::NeverPlayed);
        assert_eq!(at(None, GAP_US), Ending::NeverPlayed);
        // It may have played while nobody looked.
        assert_eq!(at(None, GAP_US + 1), Ending::Unclear);
    }

    #[test]
    fn sequences_are_checked() {
        let n = |hz, ms| Note { hz, ms };
        assert_eq!(check(&[]), Err(BadNotes::Count));
        assert_eq!(check(&[n(440, 10); NOTES_MAX + 1]), Err(BadNotes::Count));
        assert_eq!(check(&[n(440, 10); NOTES_MAX]), Ok(()));
        assert_eq!(check(&[n(100, 10), n(0, 2_000), n(4_000, 2_000)]), Ok(()));
        assert_eq!(check(&[n(440, 100), n(99, 100)]), Err(BadNotes::Hz));
        assert_eq!(check(&[n(4_001, 100)]), Err(BadNotes::Hz));
        assert_eq!(check(&[n(440, 9)]), Err(BadNotes::Ms));
        assert_eq!(check(&[n(0, 2_001)]), Err(BadNotes::Ms));
        assert_eq!(check(&[n(440, 2_000); 5]), Ok(()));
        let mut long = Vec::from([n(440, 2_000); 5]);
        long.push(n(0, 10));
        assert_eq!(check(&long), Err(BadNotes::Total));
        assert_eq!(check(&[n(440, u16::MAX); NOTES_MAX]), Err(BadNotes::Ms));
    }
}

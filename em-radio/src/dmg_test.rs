//! Bench-only corruption of clean received frames (feature `dmg-test`), to exercise damaged-packet
//! recovery on hardware without waiting for real CRC failures. Never part of a shipped image.

/// The share of clean frames corrupted until a command changes it, in percent (1 in 3).
pub(crate) const DEFAULT_PCT: u8 = 33;

/// Length of the corrupted run, in bytes (shorter for a shorter frame).
const RUN_BYTES: usize = 5;
/// Fewest and most bits flipped in the run.
const MIN_BITS: usize = 4;
const MAX_BITS: usize = 8;

/// A xorshift32 generator: enough for a bench knob, no crypto use.
#[derive(Debug, Clone)]
pub(crate) struct Xorshift32(u32);

impl Xorshift32 {
    /// A generator from `seed` (a zero seed is replaced, as xorshift never leaves zero).
    pub(crate) fn new(seed: u32) -> Self {
        Self(if seed == 0 { 0x9E37_79B9 } else { seed })
    }

    pub(crate) fn next_u32(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }

    /// A value in `0..n` (`n > 0`); the modulo bias is irrelevant here.
    fn below(&mut self, n: usize) -> usize {
        self.next_u32() as usize % n
    }
}

/// Whether to corrupt this frame: true for `pct` percent of calls (`pct` of 100 or more: always).
pub(crate) fn roll(rng: &mut Xorshift32, pct: u8) -> bool {
    rng.below(100) < usize::from(pct)
}

/// Flips 4 to 8 distinct bits inside one run of up to 5 contiguous bytes at a random position
/// of `frame`. An empty frame is left alone. Returns the number of bits flipped.
pub(crate) fn corrupt(rng: &mut Xorshift32, frame: &mut [u8]) -> usize {
    if frame.is_empty() {
        return 0;
    }
    let run = RUN_BYTES.min(frame.len());
    let start = rng.below(frame.len() - run + 1);
    let want = (MIN_BITS + rng.below(MAX_BITS - MIN_BITS + 1)).min(run * 8);
    let (mut mask, mut done) = (0u64, 0);
    while done < want {
        let bit = rng.below(run * 8);
        if mask & (1 << bit) == 0 {
            mask |= 1 << bit;
            frame[start + bit / 8] ^= 1 << (bit % 8);
            done += 1;
        }
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flips_four_to_eight_distinct_bits_in_one_run() {
        let mut rng = Xorshift32::new(1);
        for n in 1..=255usize {
            let orig = [0x5Au8; 255];
            let mut f = orig;
            let flipped = corrupt(&mut rng, &mut f[..n]);
            assert!((MIN_BITS.min(n * 8)..=MAX_BITS).contains(&flipped), "{n}");
            assert_eq!(f[n..], orig[n..], "bytes past the frame stay");
            let bits: usize = f
                .iter()
                .zip(&orig)
                .map(|(a, b)| (a ^ b).count_ones() as usize)
                .sum();
            assert_eq!(bits, flipped, "distinct bits");
            let mut changed = (0..n).filter(|&i| f[i] != orig[i]);
            let first = changed.next().unwrap();
            let span = changed.next_back().unwrap_or(first) - first + 1;
            assert!(span <= RUN_BYTES, "{n}: span {span}");
        }
    }

    #[test]
    fn empty_frame_is_untouched() {
        assert_eq!(corrupt(&mut Xorshift32::new(7), &mut []), 0);
    }

    #[test]
    fn zero_seed_still_runs_and_roll_bounds_hold() {
        let mut rng = Xorshift32::new(0);
        assert_ne!(rng.next_u32(), 0);
        assert!((0..1000).all(|_| !roll(&mut rng, 0)));
        assert!((0..1000).all(|_| roll(&mut rng, 100)));
        let hits = (0..10_000).filter(|_| roll(&mut rng, DEFAULT_PCT)).count();
        assert!((2_800..3_800).contains(&hits), "{hits}");
    }
}

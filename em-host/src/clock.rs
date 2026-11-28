//! Simulated time and randomness.

use std::cell::Cell;
use std::rc::Rc;

use meshcore::rng::{CryptoRng, Rng};
use meshcore::time::MillisClock;

/// The simulation clock. Internally a `u64` millisecond count since the start of the run; the
/// nodes see it as a wrapping `u32` shifted by a start offset, so the 49.7-day wrap can be
/// reached in a short test. Clones share the same time.
#[derive(Clone, Debug)]
pub struct SimClock {
    elapsed: Rc<Cell<u64>>,
    offset: u32,
}

impl SimClock {
    /// A clock at 0 ms elapsed whose wrapped view starts at `start_offset`.
    pub fn new(start_offset: u32) -> Self {
        Self {
            elapsed: Rc::new(Cell::new(0)),
            offset: start_offset,
        }
    }

    /// Milliseconds elapsed since the start of the run (no wrap, no offset).
    pub fn elapsed_ms(&self) -> u64 {
        self.elapsed.get()
    }

    /// The wrapped 32-bit view the nodes see.
    pub fn wrapped(&self) -> u32 {
        self.wrap(self.elapsed.get())
    }

    /// The wrapped view of an elapsed time.
    pub fn wrap(&self, elapsed_ms: u64) -> u32 {
        self.offset.wrapping_add(elapsed_ms as u32)
    }

    /// The start offset of the wrapped view.
    pub fn offset(&self) -> u32 {
        self.offset
    }

    /// Moves time forward; going backwards is ignored (time only moves forward).
    pub fn advance_to(&self, elapsed_ms: u64) {
        if elapsed_ms > self.elapsed.get() {
            self.elapsed.set(elapsed_ms);
        }
    }
}

impl MillisClock for SimClock {
    fn millis(&self) -> u32 {
        self.wrapped()
    }
}

/// A seeded splitmix64 generator. **Not cryptographic**: it exists to make a run repeatable.
/// Identities generated from it are sim-only and must never be used on a real network.
#[derive(Clone, Debug)]
pub struct SimRng {
    state: u64,
}

impl SimRng {
    /// A generator from `seed`.
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// The next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A uniform value in `0.0..1.0`.
    pub fn next_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }
}

impl Rng for SimRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for chunk in dest.chunks_mut(8) {
            let b = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&b[..chunk.len()]);
        }
    }
}

/// The entropy source handed to role boot for identity generation: a seeded splitmix64 on a
/// stream distinct from the node's [`SimRng`].
///
/// It implements [`CryptoRng`] only so the roles can generate identities in the simulator. It is
/// **deterministic and sim-only**: identities it produces are guessable from the seed and must
/// never be used on a real network.
#[derive(Clone, Debug)]
pub struct SimIdRng(SimRng);

impl SimIdRng {
    /// A generator for the node seeded with `node_seed`.
    pub fn new(node_seed: u64) -> Self {
        Self(SimRng::new(node_seed ^ 0xA5A5_5A5A_D3C3_3C3D))
    }
}

impl Rng for SimIdRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.0.fill_bytes(dest);
    }
}

// Deliberate: simulation only, see the type documentation.
impl CryptoRng for SimIdRng {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_view_wraps_and_internal_does_not() {
        let c = SimClock::new(u32::MAX - 10);
        c.advance_to(20);
        assert_eq!(c.wrapped(), 9);
        assert_eq!(c.elapsed_ms(), 20);
        c.advance_to(5);
        assert_eq!(c.elapsed_ms(), 20);
    }

    #[test]
    fn id_rng_is_a_distinct_repeatable_stream() {
        let (mut a, mut b, mut r) = (SimIdRng::new(5), SimIdRng::new(5), SimRng::new(5));
        let (mut x, mut y, mut z) = ([0u8; 32], [0u8; 32], [0u8; 32]);
        a.fill_bytes(&mut x);
        b.fill_bytes(&mut y);
        r.fill_bytes(&mut z);
        assert_eq!(x, y);
        assert_ne!(x, z);
    }

    #[test]
    fn rng_is_repeatable() {
        let (mut a, mut b) = (SimRng::new(3), SimRng::new(3));
        let (mut x, mut y) = ([0u8; 13], [0u8; 13]);
        a.fill_bytes(&mut x);
        b.fill_bytes(&mut y);
        assert_eq!(x, y);
        assert!((0.0..1.0).contains(&a.next_f32()));
    }
}

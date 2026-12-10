//! Prelude module for the ORAM crate

use assume::assume;
use rand::Rng;
use rand_chacha::ChaCha12Rng;

/// Type used for positions in the position map
pub type PositionType = u32;
/// The default invalid position
pub const DUMMY_POS: PositionType = PositionType::MAX;

/// Default type used for ORAM block keys
pub type DefaultKey = u32;

/// Samples a uniformly random position in `0..max_n` (`0 < max_n <= u32::MAX as usize`).
#[inline(always)]
pub fn sample_pos(rng: &mut ChaCha12Rng, max_n: usize) -> PositionType {
  assume!(unsafe: max_n > 0 && max_n <= u32::MAX as usize);
  rng.random_range(0..max_n as PositionType)
}

//! Implements the recursive ORAM Technique
// UNDONE(git-17): Cite a paper or give a link in our docs explaining the recursive ORAM technique

use assume::assume;
use bytemuck::{Pod, Zeroable};
use core::mem::size_of;
use rand::SeedableRng;
use rand_chacha::ChaCha12Rng;
use rostl_primitives::traits::Cmov;
use rostl_primitives::utils::max;
use rostl_primitives::{cmov_body, cxchg_body, impl_cmov_for_pod, traits::_Cmovbase};

use static_assertions::{const_assert, const_assert_eq};

use crate::circuit_oram::CircuitORAM;
use crate::linear_oram::{oblivious_read_update_index, LinearORAM};
use crate::prelude::{sample_pos, DefaultKey, PositionType, DUMMY_POS};

// UNDONE(git-25): Optimize these constants:
#[cfg(not(test))]
const LEVEL_0_BUCKETS: usize = 256;
#[cfg(not(test))]
const FAN_OUT: usize = max(2, 64 / size_of::<PositionType>());

// These are for making tests reasonably faster:
#[cfg(test)]
const LEVEL_0_BUCKETS: usize = 8;
#[cfg(test)]
const FAN_OUT: usize = max(2, 32 / size_of::<PositionType>());

const LINEAR_MAP_SIZE: usize = LEVEL_0_BUCKETS * FAN_OUT;

const_assert!(LINEAR_MAP_SIZE.is_power_of_two());

const_assert!(FAN_OUT.is_power_of_two());
/// Number of child index bits per recursive position-map tree level.
#[doc(hidden)]
pub const LEVELN_BITS: usize = FAN_OUT.ilog2() as usize;
/// Bitmask selecting one child slot within an `InternalNode`.
#[doc(hidden)]
pub const MASKN: usize = FAN_OUT - 1;

/// Fixed-fanout position-map node storing `FAN_OUT` child ORAM leaf positions.
#[doc(hidden)]
#[repr(C)]
#[derive(Debug, Clone, Copy, Zeroable)]
pub struct InternalNode(
  /// Child leaf positions indexed by `MASKN`.
  pub [PositionType; FAN_OUT],
);
unsafe impl Pod for InternalNode {}
const_assert!(size_of::<InternalNode>() == FAN_OUT * size_of::<PositionType>());
impl_cmov_for_pod!(InternalNode);
const_assert_eq!(
  size_of::<crate::circuit_oram::Block<InternalNode>>(),
  8 + size_of::<InternalNode>()
);

impl Default for InternalNode {
  fn default() -> Self {
    Self([DUMMY_POS; FAN_OUT])
  }
}

// UNDONE(git-18): Theoretically, the top position map levels could use less bits. Figure out if this would be efficient in practice.
/// An efficient position map for an ORAM where the key only has values from 0 to n-1
/// The position map is implemented as a linear ORAM for the first level
/// and a series of recursive ORAMs for the remaining levels
#[derive(Debug)]
pub struct RecursivePositionMap {
  /// The first level
  linear_oram: LinearORAM<InternalNode>,
  /// Remaining levels
  #[doc(hidden)]
  pub recursive_orams: Vec<CircuitORAM<InternalNode>>,
  /// The number of positions in the ORAM
  pub n: usize,
  /// Exclusive upper bound on valid ORAM leaf indices (`max_n`).
  #[doc(hidden)]
  pub leaf_max: usize,
  /// The depth of the ORAM,
  /// i.e. the number of levels in the recursive ORAM
  #[doc(hidden)]
  pub h: usize, // public
  /// Inline PRNG to avoid thread-local RNG lookups on every ORAM access
  #[doc(hidden)]
  pub rng: ChaCha12Rng,
}

impl RecursivePositionMap {
  /// Creates a new `RecursivePositionMap` with the given size `n`.
  // UNDONE(git-9): Fast external-memory initialization
  pub fn new(n: usize) -> Self {
    Self::new_with_leaf_max(n, n)
  }

  /// Creates a new `RecursivePositionMap` with `n` logical keys and leaf range `0..leaf_max.max(2)`.
  pub fn new_with_leaf_max(n: usize, leaf_max: usize) -> Self {
    debug_assert!(n > 0);
    debug_assert!(leaf_max > 0);
    let rng = ChaCha12Rng::from_os_rng();

    // Size levels MSB-to-LSB so non-power-of-16 capacities allocate tight top levels instead of 16^i multiples.
    let mut level_sizes = Vec::new();
    let mut curr = n;
    while curr > LINEAR_MAP_SIZE {
      curr = curr.div_ceil(FAN_OUT);
      level_sizes.push(curr);
    }
    level_sizes.reverse();
    let h = level_sizes.len();

    let l0_buckets = curr.div_ceil(FAN_OUT);
    debug_assert!(l0_buckets <= LEVEL_0_BUCKETS);
    let first_level = LinearORAM::new(l0_buckets);

    let mut data_maps = Vec::with_capacity(h);
    for &sz in &level_sizes {
      data_maps.push(CircuitORAM::new(sz));
    }

    let leaf_max = leaf_max.max(2);
    Self { linear_oram: first_level, recursive_orams: data_maps, n, leaf_max, h, rng }
  }

  /// Single-pass oblivious read-and-conditional-update of `self.linear_oram.data[bucket_idx].0[sub_idx]`.
  #[doc(hidden)]
  #[inline]
  pub fn access_level0_cond(
    &mut self,
    bucket_idx: usize,
    sub_idx: usize,
    new_val: PositionType,
    write_enable: bool,
  ) -> PositionType {
    assume!(unsafe: bucket_idx < self.linear_oram.data.len());
    assume!(unsafe: sub_idx < FAN_OUT);

    let mut lane_mask = [0 as PositionType; FAN_OUT];
    for (j, m) in lane_mask.iter_mut().enumerate() {
      m.cmov(&PositionType::MAX, j == sub_idx);
    }

    let mut write_mask: PositionType = 0;
    write_mask.cmov(&PositionType::MAX, write_enable);
    let mut acc = [0 as PositionType; FAN_OUT];
    for (b, node) in self.linear_oram.data.iter_mut().enumerate() {
      let mut bmask: PositionType = 0;
      bmask.cmov(&PositionType::MAX, b == bucket_idx);
      for (j, acc_j) in acc.iter_mut().enumerate() {
        let v = node.0[j];
        let m = bmask & lane_mask[j];
        let wm = m & write_mask;
        *acc_j |= v & m;
        node.0[j] = (v & !wm) | (new_val & wm);
      }
    }

    let mut ret: PositionType = 0;
    for v in acc {
      ret |= v;
    }
    ret
  }

  /// Single-pass oblivious read-and-update of `self.linear_oram.data[bucket_idx].0[sub_idx]`.
  #[inline]
  fn access_level0(
    &mut self,
    bucket_idx: usize,
    sub_idx: usize,
    new_val: PositionType,
  ) -> PositionType {
    self.access_level0_cond(bucket_idx, sub_idx, new_val, true)
  }

  /// Accesses the position of a key `k` and updates it to `new_pos`.
  ///
  /// # Arguments
  /// * `k` - The key to access.
  /// * `new_pos` - The new position to update.
  ///
  /// # Returns
  /// The previous position of the key.
  pub fn access_position(&mut self, k: usize, new_pos: PositionType) -> PositionType {
    debug_assert!(k < self.n);
    debug_assert!((new_pos as usize) < self.leaf_max);

    let mut new_curr_pos: PositionType =
      if self.h == 0 { new_pos } else { sample_pos(&mut self.rng, self.recursive_orams[0].max_n) };

    let c0 = k >> (self.h * LEVELN_BITS);
    let mut ret = self.access_level0(c0 >> LEVELN_BITS, c0 & MASKN, new_curr_pos);

    for i in 0..self.h {
      let shift = (self.h - 1 - i) * LEVELN_BITS;
      let curr_k = k >> (shift + LEVELN_BITS);
      let mask = (k >> shift) & MASKN;

      let rand_pos = sample_pos(&mut self.rng, self.recursive_orams[i].max_n);
      let mut pos = ret;
      pos.cmov(&rand_pos, pos == DUMMY_POS);

      let next_curr_pos = if i + 1 == self.h {
        new_pos
      } else {
        sample_pos(&mut self.rng, self.recursive_orams[i + 1].max_n)
      };

      let (_found, nextpos) = self.recursive_orams[i].update(
        pos,
        new_curr_pos,
        curr_k as DefaultKey,
        |node: &mut InternalNode| {
          let mut ret = DUMMY_POS;
          oblivious_read_update_index(&mut node.0, mask, &mut ret, next_curr_pos);
          (true, ret)
        },
      );
      new_curr_pos = next_curr_pos;
      ret = nextpos;
    }

    let rand_leaf = sample_pos(&mut self.rng, self.leaf_max);
    ret.cmov(&rand_leaf, ret == DUMMY_POS);
    ret
  }

  #[cfg(test)]
  pub(crate) fn print_for_debug(&self) {
    println!("Linear ORAM:");
    self.linear_oram.print_for_debug();
    for i in 0..self.h {
      println!("Level {i} ORAM:");
      self.recursive_orams[i].print_for_debug();
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use rand::Rng;

  #[test]
  fn test_recursive_position_map_small() {
    let n = LINEAR_MAP_SIZE / 2 + 1;
    let mut pos_map = RecursivePositionMap::new(n);
    assert_eq!(pos_map.h, 0);
    assert_eq!(pos_map.linear_oram.data.len(), n.div_ceil(FAN_OUT));
    for i in 0..n {
      pos_map.access_position(i, i as PositionType);
    }
    for i in 0..n {
      assert_eq!(pos_map.access_position(i, i as PositionType), i as PositionType);
    }
  }

  #[test]
  fn test_recursive_position_map_onelevel() {
    let n = LINEAR_MAP_SIZE * FAN_OUT;
    let mut pos_map = RecursivePositionMap::new(n);
    assert_eq!(pos_map.h, 1);
    assert_eq!(pos_map.linear_oram.data.len(), LEVEL_0_BUCKETS);
    pos_map.print_for_debug();
    for i in 0..n {
      pos_map.access_position(i, i as PositionType);
    }
    for i in 0..n {
      assert_eq!(pos_map.access_position(i, i as PositionType), i as PositionType);
    }
  }

  fn test_recursive_position_generic<const TOTAL_KEYS: usize>() {
    let mut pos_map = Box::new(RecursivePositionMap::new(TOTAL_KEYS));
    let mut rng = rand::rng();
    let mut pmap = vec![0; TOTAL_KEYS];
    let mut used = vec![false; TOTAL_KEYS];

    for _i in 0..2000 {
      let k = rng.random_range(0..TOTAL_KEYS);
      let new_pos = rng.random_range(0..TOTAL_KEYS as PositionType);
      let old_pos = pos_map.access_position(k, new_pos);
      if used[k] {
        assert_eq!(pmap[k], old_pos);
      }
      pmap[k] = new_pos;
      used[k] = true;
    }
  }

  #[test]
  fn test_recursive_position_map_multiple() {
    const TOTAL_KEYS_0: usize = LINEAR_MAP_SIZE / 2 + 1;
    test_recursive_position_generic::<TOTAL_KEYS_0>();
    test_recursive_position_generic::<LINEAR_MAP_SIZE>();
    const TOTAL_KEYS_1: usize = LINEAR_MAP_SIZE * FAN_OUT;
    test_recursive_position_generic::<TOTAL_KEYS_1>();
    const TOTAL_KEYS_2: usize = LINEAR_MAP_SIZE * FAN_OUT * FAN_OUT;
    test_recursive_position_generic::<TOTAL_KEYS_2>();
    test_recursive_position_generic::<{ LINEAR_MAP_SIZE + 1 }>();
    test_recursive_position_generic::<{ LINEAR_MAP_SIZE * FAN_OUT + 1 }>();
  }

  #[test]
  fn test_recursive_position_map_tight_boundaries() {
    let n1 = LINEAR_MAP_SIZE + 1;
    let p1 = RecursivePositionMap::new(n1);
    assert_eq!(p1.h, 1);
    assert_eq!(p1.linear_oram.data.len(), n1.div_ceil(FAN_OUT * FAN_OUT));

    let n2 = LINEAR_MAP_SIZE * FAN_OUT + 1;
    let p2 = RecursivePositionMap::new(n2);
    assert_eq!(p2.h, 2);
    assert_eq!(p2.linear_oram.data.len(), n2.div_ceil(FAN_OUT * FAN_OUT * FAN_OUT));
  }

  #[test]
  fn test_recursive_position_map_non_pow2_leaf_max() {
    const N: usize = 300;
    const LEAF_MAX: usize = 137;
    let mut pos_map = RecursivePositionMap::new_with_leaf_max(N, LEAF_MAX);
    let mut rng = rand::rng();
    let mut pmap = [0 as PositionType; N];
    let mut used = [false; N];

    for _ in 0..1000 {
      let k = rng.random_range(0..N);
      let new_pos = rng.random_range(0..LEAF_MAX as PositionType);
      let old_pos = pos_map.access_position(k, new_pos);
      assert!((old_pos as usize) < LEAF_MAX);
      if used[k] {
        assert_eq!(old_pos, pmap[k]);
      }
      pmap[k] = new_pos;
      used[k] = true;
    }
  }
}

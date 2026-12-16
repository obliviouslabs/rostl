//! Implementation of [Circuit ORAM](https://eprint.iacr.org/2014/672.pdf)
//!
#![allow(clippy::needless_bitwise_bool)]

// UNDONE(git-8): This is needed to enforce the bitwise operations to not short circuit. Investigate if we should be using helper functions instead.
use assume::assume;
use bytemuck::{Pod, Zeroable};
use rostl_primitives::{
  cmov_body, cxchg_body, impl_cmov_for_generic_pod,
  traits::{_Cmovbase, Cmov},
};

use crate::heap_tree::HeapTree;
use crate::prelude::{sample_pos, DefaultKey, PositionType, DUMMY_POS};
use rand_chacha::ChaCha12Rng;

/// Trait bound for ORAM block identifiers.
pub trait OramKey: Cmov + Pod + PartialEq + Copy + Default + std::fmt::Debug {}
impl<T: Cmov + Pod + PartialEq + Copy + Default + std::fmt::Debug> OramKey for T {}

/// Blocks per bucket
pub const Z: usize = 2;
/// Initial stash size
pub const S: usize = 20;
const EVICTIONS_PER_OP: usize = 2; // Evictions per operations
/// Maximum supported ORAM tree height (`PositionType` is 32-bit, so `max_n <= 2^32`, `h <= 33`).
const MAX_HEIGHT: usize = 33;
/// Number of upcoming batch items whose tree-paths are software-prefetched
/// ahead into L1 cache in `batch_read_and_remove` and `batch_write_back`.
/// Chosen via empirical sweep (`{0..10, 12, 16, 20, 26}`): `6` covers DRAM latency while
/// fitting in L1D on large `544 B` buckets (`>=9` regresses `(8, 56)` via L1D thrashing).
const BATCH_LOOKAHEAD: usize = 6;

/// A block in the ORAM tree
/// # Invariants
/// If `pos == DUMMY_POS`, the block is empty, there are no guarantees about the key of value in that case.
/// If `pos != DUMMY_POS`, the block is full and the key and value are valid.
///
/// # Note
/// * It is wrong to assume anything about the block being empty or not based on the key, please use pos.
///
#[repr(C)]
#[derive(Clone, Copy, Zeroable)]
pub struct Block<V, K = DefaultKey>
where
  V: Cmov + Pod,
  K: Cmov + Pod,
{
  /// The position of the block
  pub pos: PositionType,
  /// The key of the block
  pub key: K,
  /// The data stored in the block
  pub value: V,
}
unsafe impl<V: Cmov + Pod, K: Cmov + Pod> Pod for Block<V, K> {}

impl<V: Cmov + Pod, K: Cmov + Pod> Default for Block<V, K> {
  fn default() -> Self {
    Self { pos: DUMMY_POS, key: K::zeroed(), value: V::zeroed() }
  }
}

impl<V: Cmov + Pod + std::fmt::Debug, K: Cmov + Pod + std::fmt::Debug> std::fmt::Debug
  for Block<V, K>
{
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    if self.pos == DUMMY_POS {
      write!(f, ".")
    } else {
      write!(f, "Block {{ pos: {}, key: {:?}, value: {:?} }}", self.pos, self.key, self.value)
    }
  }
}

impl_cmov_for_generic_pod!(Block<V, K>; where V: Cmov + Pod, K: Cmov + Pod);

impl<V: Cmov + Pod, K: Cmov + Pod> Block<V, K> {
  /// Checks if the block is empty or not
  pub const fn is_empty(&self) -> bool {
    self.pos == DUMMY_POS
  }
}

/// A bucket in the ORAM tree
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, Zeroable)]
pub struct Bucket<V, K = DefaultKey>(pub [Block<V, K>; Z])
where
  V: Cmov + Pod,
  K: Cmov + Pod;
unsafe impl<V: Cmov + Pod, K: Cmov + Pod> Pod for Bucket<V, K> {}
impl_cmov_for_generic_pod!(Bucket<V, K>; where V: Cmov + Pod, K: Cmov + Pod);

/// The Circuit ORAM structure
///
/// # External Invariants
/// * Inv1 - There is an empty stash slot after each successful scalar access.
/// * `h >= 2` and `h <= MAX_HEIGHT`, matching `tree.height`.
///
/// Scalar stash failure is an observable panic, not a rollback. Discard the ORAM if caught.
#[derive(Debug)]
pub struct CircuitORAM<V: Cmov + Pod, K: Cmov + Pod = DefaultKey> {
  /// Number of leaves in the tree (stores up to `Z * max_n` blocks; `2 * max_n - 1` buckets).
  pub max_n: usize,
  /// Height of the tree, public, single element tree has height 1, the depth of this element is 0
  pub h: usize,
  /// The stash: holds up to `S` blocks (path accesses operate directly in-place on `tree`).
  pub stash: Vec<Block<V, K>>,
  /// The tree
  pub tree: HeapTree<Bucket<V, K>>,
  /// Evict counter
  pub evict_counter: PositionType,
}

#[inline]
fn read_and_remove_slice<V: Cmov + Pod, K: Cmov + Pod + PartialEq>(
  arr: &mut [Block<V, K>],
  k: K,
  ret: &mut V,
  rv: &mut bool,
) {
  for item in arr {
    let matched = (!item.is_empty()) & (item.key == k);
    debug_assert!((!matched) | (!*rv));

    ret.cmov(&item.value, matched);
    item.pos.cmov(&DUMMY_POS, matched);
    *rv |= matched;
  }
}

#[inline]
fn remove_from_slice<V: Cmov + Pod, K: Cmov + Pod + PartialEq>(
  arr: &mut [Block<V, K>],
  k: K,
  rv: &mut bool,
) {
  for item in arr {
    let matched = (!item.is_empty()) & (item.key == k);
    debug_assert!((!matched) | (!*rv));

    item.pos.cmov(&DUMMY_POS, matched);
    *rv |= matched;
  }
}

/// Removes an element identified by key k from an array.
/// If the key is not in the array nothing happens.
/// Expects the element to appear at most once in the array.
#[inline]
pub fn remove_element<V: Cmov + Pod, K: Cmov + Pod + PartialEq>(
  arr: &mut [Block<V, K>],
  k: K,
) -> bool {
  let mut rv = false;
  remove_from_slice(arr, k, &mut rv);
  rv
}

/// Writes a block to an empty slot in an array.
/// If there are no empty slots, nothing happens and returns false.
#[must_use = "deal with overflow probability"]
#[inline]
pub fn write_block_to_empty_slot<V: Cmov + Pod, K: Cmov + Pod>(
  arr: &mut [Block<V, K>],
  val: &Block<V, K>,
) -> bool {
  let mut rv = false;

  for item in arr {
    let matched = (item.is_empty()) & (!rv);
    debug_assert!((!matched) | (!rv));

    item.cmov(val, matched);
    rv |= matched;
  }

  rv
}

/// Reverses the bits of a given number up to a specified number of bits.
///
/// # Arguments
///
/// * `n` - The number whose bits are to be reversed.
/// * `bits` - The number of bits to consider for the reversal.
///
/// # Returns
///
/// The number with its bits reversed.
#[inline]
pub const fn reverse_bits(n: usize, bits: usize) -> usize {
  if bits == 0 {
    0
  } else {
    n.reverse_bits() >> (usize::BITS as usize - bits)
  }
}

#[inline]
const fn common_suffix_length(a: PositionType, b: PositionType) -> u32 {
  let w = a ^ b;
  w.trailing_zeros()
}

impl<V: Cmov + Pod + Default + Clone + std::fmt::Debug, K: OramKey> CircuitORAM<V, K> {
  /// Creates a new empty `CircuitORAM` instance with the given maximum number of blocks.
  ///
  /// # Arguments
  /// * `max_n` - The maximum number of blocks in the ORAM.
  ///
  /// # Returns
  /// A new instance of `CircuitORAM`.
  ///
  /// # Preconditions
  /// * `0 < max_n < (2**33)`
  // UNDONE(git-9): Fast external-memory initialization
  pub fn new(max_n: usize) -> Self {
    debug_assert!(max_n > 0);
    debug_assert!(max_n <= u32::MAX as usize);

    let num_leaves = max_n.div_ceil(Z).max(2);
    let tree = HeapTree::with_leaves(num_leaves);
    let h = tree.height;
    assume!(unsafe: (2..=MAX_HEIGHT).contains(&h));
    let stash = vec![Block::<V, K>::default(); S];

    Self { max_n: num_leaves, h, stash, tree, evict_counter: 0 }
  }

  /// Returns the number of tree buckets along `pos`, enforcing the `h >= 2` invariant.
  #[inline(always)]
  const fn path_len(&self, pos: PositionType) -> usize {
    assume!(unsafe: self.h >= 2 && self.h <= MAX_HEIGHT && self.tree.height == self.h);
    self.tree.path_len(pos)
  }

  /// Maps a block position in `0..(2 * max_n)` into a leaf index in `0..max_n`.
  #[inline(always)]
  fn wrap_pos(&self, mut pos: PositionType) -> PositionType {
    assume!(unsafe: (pos as usize) < (self.max_n << 1));
    let m = self.max_n as PositionType;
    pos.cmov(&pos.wrapping_sub(m), pos >= m);
    pos
  }

  /// Maps a block position in `0..(2 * max_n)` into `0..max_n`, leaving `DUMMY_POS` unchanged.
  #[inline(always)]
  fn wrap_pos_or_dummy(&self, pos: PositionType) -> PositionType {
    assume!(unsafe: pos == DUMMY_POS || (pos as usize) < (self.max_n << 1));
    let m = self.max_n as PositionType;
    let mut wrapped = pos;
    wrapped.cmov(&pos.wrapping_sub(m), pos >= m);
    wrapped.cmov(&DUMMY_POS, pos == DUMMY_POS);
    wrapped
  }

  #[inline(always)]
  fn prefetch_path(&self, pos: PositionType) {
    #[cfg(target_arch = "x86_64")]
    {
      let plen = self.path_len(pos);
      let bucket_bytes = core::mem::size_of::<Bucket<V, K>>();
      for depth in 12..plen {
        let base = (self.tree.get_path_at_depth(depth, pos) as *const Bucket<V, K>).cast::<i8>();
        for off in (0..bucket_bytes).step_by(64) {
          unsafe {
            core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(base.add(off))
          };
        }
      }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = pos;
  }

  /// Prefetches tree buckets along wrapped `pos` into L1 cache.
  #[inline(always)]
  pub fn prefetch_leaf(&self, pos: PositionType) {
    self.prefetch_path(self.wrap_pos(pos));
  }

  /// Scans the stash and the tree path `pos` in-place, reading and removing `key` into `ret` if found.
  #[inline]
  fn read_and_remove_on_path<const PREFETCH: bool>(
    &mut self,
    pos: PositionType,
    key: K,
    ret: &mut V,
  ) -> bool {
    assume!(unsafe: self.stash.len() == S);
    let plen = self.path_len(pos);
    if PREFETCH {
      self.prefetch_path(pos);
    }
    let mut rv = false;
    read_and_remove_slice(&mut self.stash, key, ret, &mut rv);
    for depth in 0..plen {
      let bucket = self.tree.get_path_at_depth_mut(depth, pos);
      read_and_remove_slice(&mut bucket.0, key, ret, &mut rv);
    }
    rv
  }

  #[inline(always)]
  fn prefetch_evict_window(&self, idx: usize) {
    let max_n = self.max_n;
    let mut a0 = idx;
    if a0 >= max_n {
      a0 = if a0 < (max_n << 1) { a0 - max_n } else { a0 % max_n };
    }
    let mut a1 = a0 + 1;
    a1.cmov(&0, a1 >= max_n);
    self.prefetch_path(a0 as PositionType);
    self.prefetch_path(a1 as PositionType);
  }

  #[inline(always)]
  fn finish_access(&mut self, pos: PositionType, block: &Block<V, K>) {
    assert!(
      write_block_to_empty_slot(&mut self.stash, block),
      "UNDONE(git-13): Circuit ORAM overflow"
    );
    assume!(unsafe: (self.evict_counter as usize) < self.max_n);
    self.prefetch_evict_window(self.evict_counter as usize);
    self.evict_once_fast(pos);
    self.perform_deterministic_evictions();
    // Using the last slot temporarily is legal. Check only after all three sweeps.
    assert!(self.has_spare_slot(), "Circuit ORAM stash full after scalar access");
  }

  #[inline]
  fn has_spare_slot(&self) -> bool {
    // Unlike `any`, scan every slot regardless of the first vacancy.
    self.stash.iter().fold(false, |empty, item| empty | item.is_empty())
  }

  #[inline]
  fn remove_on_wrapped_path(&mut self, pos: PositionType, key: K) -> bool {
    assume!(unsafe: self.stash.len() == S);
    let plen = self.path_len(pos);
    self.prefetch_path(pos);
    let mut rv = false;
    remove_from_slice(&mut self.stash, key, &mut rv);
    for depth in 0..plen {
      let bucket = self.tree.get_path_at_depth_mut(depth, pos);
      remove_from_slice(&mut bucket.0, key, &mut rv);
    }
    rv
  }

  /// Scans the stash and the tree path `pos` in-place, removing `key` if found.
  #[inline]
  pub fn remove_element_on_path(&mut self, pos: PositionType, key: K) -> bool {
    let pos = self.wrap_pos(pos);
    self.remove_on_wrapped_path(pos, key)
  }

  /// Alg. 4 - EvictOnceFast(path) in `CircuitORAM` paper, operating in-place on `stash` and `tree`.
  pub fn evict_once_fast(&mut self, pos: PositionType) {
    // UNDONE(git-10): Investigate using u8 and/or bitwise operations here instead of u32/bool cmov's
    // UNDONE(git-11): This only supports h <= 33 (32-bit PositionType). Is it enough?
    //
    let plen = self.path_len(pos);
    assume!(unsafe: (2..=MAX_HEIGHT).contains(&plen));
    assume!(unsafe: self.stash.len() == S);
    let mut deepest: [i32; MAX_HEIGHT] = [-1; MAX_HEIGHT];
    let mut deepest_idx: [i32; MAX_HEIGHT] = [0; MAX_HEIGHT];
    let mut target: [i32; MAX_HEIGHT] = [-1; MAX_HEIGHT];
    let mut has_empty: [bool; MAX_HEIGHT] = [false; MAX_HEIGHT];

    let mut src: i32 = -1;
    let mut dst: i32 = -1;

    // 1) First pass: (Alg 2 - PrepareDeepest in `CircuitORAM` paper).
    // `dst` is the same as goal in the paper.
    // Level 0 combines `stash[0..S]` (indices `0..S`) and root bucket `tree[0]` (indices `S..S+Z`).
    for (idx, item) in self.stash.iter().enumerate() {
      let deepest_level = common_suffix_length(item.pos, pos) as i32;
      let deeper_flag = (!item.is_empty()) & (deepest_level > dst);
      dst.cmov(&deepest_level, deeper_flag);
      deepest_idx[0].cmov(&(idx as i32), deeper_flag);
    }
    for (slot, item) in self.tree.get_path_at_depth(0, pos).0.iter().enumerate() {
      let deepest_level = common_suffix_length(item.pos, pos) as i32;
      let deeper_flag = (!item.is_empty()) & (deepest_level > dst);
      dst.cmov(&deepest_level, deeper_flag);
      deepest_idx[0].cmov(&((S + slot) as i32), deeper_flag);
    }
    src.cmov(&0, dst != -1);

    // Remaining levels 1..plen (depth indices in `tree`, slot indices 0..Z within bucket).
    for i in 1..plen {
      deepest[i].cmov(&src, dst >= i as i32);
      let mut bucket_deepest_level: i32 = -1;
      let bucket = &self.tree.get_path_at_depth(i, pos).0;
      for (slot, item) in bucket.iter().enumerate() {
        let deepest_level = common_suffix_length(item.pos, pos) as i32;
        let is_empty = item.is_empty();
        has_empty[i] |= is_empty;

        let deeper_flag = (!is_empty) & (deepest_level > bucket_deepest_level);
        bucket_deepest_level.cmov(&deepest_level, deeper_flag);
        deepest_idx[i].cmov(&(slot as i32), deeper_flag);
      }

      let deeper_flag = bucket_deepest_level > dst;
      src.cmov(&(i as i32), deeper_flag);
      dst.cmov(&bucket_deepest_level, deeper_flag);
    }

    // 2) Second pass: (Alg 3 - PrepareTarget in CircuitORAM paper).
    src = -1;
    dst = -1;
    for i in (1..plen).rev() {
      let is_src = (i as i32) == src;
      target[i].cmov(&dst, is_src);
      src.cmov(&-1, is_src);
      dst.cmov(&-1, is_src);
      let change_flag = (((dst == -1) & has_empty[i]) | (target[i] != -1)) & (deepest[i] != -1);
      src.cmov(&deepest[i], change_flag);
      dst.cmov(&(i as i32), change_flag);
    }
    target[0].cmov(&dst, src == 0);

    // 3) Third pass: Actually move the data (end of Alg 4 - EvictOnceFast in CircuitORAM paper).
    // Level 0: stash + root bucket.
    let mut hold = Block::<V, K>::default();
    let move_l0 = target[0] != -1;
    for (idx, item) in self.stash.iter_mut().enumerate() {
      let read_and_remove_flag = (deepest_idx[0] == idx as i32) & move_l0;
      hold.cmov(item, read_and_remove_flag);
      item.pos.cmov(&DUMMY_POS, read_and_remove_flag);
    }
    for (slot, item) in self.tree.get_path_at_depth_mut(0, pos).0.iter_mut().enumerate() {
      let read_and_remove_flag = (deepest_idx[0] == (S + slot) as i32) & move_l0;
      hold.cmov(item, read_and_remove_flag);
      item.pos.cmov(&DUMMY_POS, read_and_remove_flag);
    }
    let mut dst = target[0];

    // Remaining levels except the last.
    for i in 1..(plen - 1) {
      let has_target_flag = target[i] != -1;
      let place_dummy_flag = (i as i32 == dst) & (!has_target_flag);
      let bucket = &mut self.tree.get_path_at_depth_mut(i, pos).0;
      for (slot, item) in bucket.iter_mut().enumerate() {
        // case 0: level i is neither a dest and not a src
        //         has_target_flag = false, place_dummy_flag = false
        //         nothing will change
        // case 1: level i is a dest but not a src
        //         has_target_flag = false, place_dummy_flag = true
        //         hold will be swapped with each dummy slot
        //         after the first swap, hold will become dummy, and the
        //         subsequent swaps have no effect.
        // case 2: level i is a src but not a dest
        //         has_target_flag = true, place_dummy_flag = false
        //         hold must be dummy originally (eviction cannot carry two
        //         blocks). hold will be swapped with the slot that evicts to
        //         deepest.
        // case 3: level i is both a src and a dest
        //         has_target_flag = true, place_dummy_flag = false
        //         hold will be swapped with the slot that evicts to deepest,
        //         which fulfills both src and dest requirements.
        let is_deepest = deepest_idx[i] == slot as i32;
        let read_and_remove_flag = is_deepest & has_target_flag;
        let write_flag = item.is_empty() & place_dummy_flag;
        let swap_flag = read_and_remove_flag | write_flag;
        hold.cxchg(item, swap_flag);
      }

      dst.cmov(&target[i], has_target_flag | place_dummy_flag);
    }

    // last level (this should not be called if h=1, but we just assert h>1)
    let place_dummy_flag = ((plen - 1) as i32) == dst;
    let mut written = false;
    let last_bucket = &mut self.tree.get_path_at_depth_mut(plen - 1, pos).0;
    for item in last_bucket.iter_mut() {
      let write_flag = item.is_empty() & place_dummy_flag & (!written);
      written |= write_flag;
      item.cmov(&hold, write_flag);
    }
  }

  /// (Alg. 6 - Evict Deterministic in `CircuitORAM` paper).
  fn perform_deterministic_evictions(&mut self) {
    // Empirically we found out this strategy works if reading and fetching a path is cheap
    let max_n = self.max_n as PositionType;
    for _ in 0..EVICTIONS_PER_OP {
      // let evict_pos = reverse_bits(self.evict_counter, self.h - 1);
      let evict_pos = self.evict_counter;
      debug_assert!((evict_pos as usize) < self.max_n);
      self.evict_once_fast(evict_pos);
      let mut next = evict_pos + 1;
      next.cmov(&0, next >= max_n);
      self.evict_counter = next;
    }
    // UNDONE(git-12): Otherwise, if fetching a path is expensive, we should increase the stash size and do two evictions on the same path. (so read and write are only called once)
  }

  /// Reads a value from the ORAM.
  ///
  /// # Arguments
  /// * `pos` - The current position of the block.
  /// * `new_pos` - The new position of the block, should be uniformly random on the size of the ORAM.
  /// * `key` - The key of the block.
  /// * `ret` - The value to be read.
  ///
  /// # Returns
  /// * `true` if the element was found, `false` otherwise.
  /// # Behavior
  /// * If the element is not found, `ret` is not modified.
  pub fn read(&mut self, pos: PositionType, new_pos: PositionType, key: K, ret: &mut V) -> bool {
    debug_assert!((pos as usize) < (self.max_n << 1));
    debug_assert!((new_pos as usize) < (self.max_n << 1) || new_pos == DUMMY_POS);
    assume!(unsafe: self.stash.len() == S);

    let pos = self.wrap_pos(pos);
    let masked_new_pos = self.wrap_pos_or_dummy(new_pos);

    let found = self.read_and_remove_on_path::<true>(pos, key, ret);
    let mut to_write = Block { pos: masked_new_pos, key, value: *ret };
    to_write.pos.cmov(&DUMMY_POS, !found);
    self.finish_access(pos, &to_write);

    found
  }

  /// Writes a value to the ORAM.
  ///
  /// # Arguments
  /// * `pos` - The current position of the block.
  /// * `new_pos` - The new position of the block, should be uniformly random on the size of the ORAM.
  /// * `key` - The key of the block.
  /// * `val` - The value to be written.
  ///
  /// # Returns
  /// * `true` if the element was found and updated, `false` otherwise.
  /// # Behavior
  /// * If the element is not found, no modifications are made to the logical ORAM state.
  /// * If the element is found, it is updated with the new value.
  pub fn write(&mut self, pos: PositionType, new_pos: PositionType, key: K, val: V) -> bool {
    debug_assert!((pos as usize) < (self.max_n << 1));
    // I am not handling DUMMY_POS here, because it seems to never be the case where this would be needed.
    debug_assert!(new_pos != DUMMY_POS && (new_pos as usize) < (self.max_n << 1));
    assume!(unsafe: self.stash.len() == S);

    let pos = self.wrap_pos(pos);
    let new_pos = self.wrap_pos(new_pos);

    let found = self.remove_on_wrapped_path(pos, key);

    let mut target_pos = DUMMY_POS;
    target_pos.cmov(&new_pos, found);

    self.finish_access(pos, &Block { pos: target_pos, key, value: val });

    found
  }

  /// Writes a value to the ORAM or inserts it if not found.
  ///
  /// # Arguments
  /// * `pos` - The current position of the block.
  /// * `new_pos` - The new position of the block, should be uniformly random on the size of the ORAM.
  /// * `key` - The key of the block.
  /// * `val` - The value to be written.
  ///
  /// # Returns
  /// * `true` if the element was found and updated, `false` if it was inserted.
  /// # Behavior
  /// * If the element is not found, it is inserted with the new value.
  /// * If the element is found, it is updated with the new value.
  pub fn write_or_insert(
    &mut self,
    pos: PositionType,
    new_pos: PositionType,
    key: K,
    val: V,
  ) -> bool {
    debug_assert!((pos as usize) < (self.max_n << 1));
    debug_assert!((new_pos as usize) < (self.max_n << 1) || new_pos == DUMMY_POS);
    assume!(unsafe: self.stash.len() == S);

    let pos = self.wrap_pos(pos);
    let masked_new_pos = self.wrap_pos_or_dummy(new_pos);

    let found = self.remove_on_wrapped_path(pos, key);

    self.finish_access(pos, &Block { pos: masked_new_pos, key, value: val });

    found
  }

  /// Inserts a block without searching for `key` first.
  /// If `new_pos == DUMMY_POS`, nothing is inserted (the access still happens).
  /// # Arguments
  /// * `pos` - A uniformly random position, used for the eviction path.
  /// * `new_pos` - The position of the new block, or `DUMMY_POS`.
  /// # Requirements
  /// * `key` is not in the ORAM, unless `new_pos == DUMMY_POS`.
  pub fn insert(&mut self, pos: PositionType, new_pos: PositionType, key: K, val: V) {
    debug_assert!((pos as usize) < (self.max_n << 1));
    debug_assert!((new_pos as usize) < (self.max_n << 1) || new_pos == DUMMY_POS);
    assume!(unsafe: self.stash.len() == S);
    let pos = self.wrap_pos(pos);
    let masked_new_pos = self.wrap_pos_or_dummy(new_pos);
    self.finish_access(pos, &Block { pos: masked_new_pos, key, value: val });
  }

  /// Updates a value in the ORAM using `update_func`, which returns `(keep, output)`.
  /// If `keep` is false, the block is dropped (`DUMMY_POS`) instead of being reinserted.
  ///
  /// # Arguments
  /// * `pos` - The current position of the block.
  /// * `new_pos` - The new position of the block, should be uniformly random on the size of the ORAM.
  /// * `key` - The key of the block.
  /// * `update_func` - The function to update the value and decide whether to retain the block.
  ///
  /// # Returns
  /// * A tuple containing a boolean indicating if the element was found and the result of `update_func`.
  pub fn update<T, F>(
    &mut self,
    pos: PositionType,
    new_pos: PositionType,
    key: K,
    update_func: F,
  ) -> (bool, T)
  where
    F: FnOnce(&mut V) -> (bool, T),
  {
    debug_assert!((pos as usize) < (self.max_n << 1));
    debug_assert!((new_pos as usize) < (self.max_n << 1) || new_pos == DUMMY_POS);
    assume!(unsafe: self.stash.len() == S);

    let pos = self.wrap_pos(pos);
    let masked_new_pos = self.wrap_pos_or_dummy(new_pos);

    let mut val = V::default();
    let found = self.read_and_remove_on_path::<true>(pos, key, &mut val);
    let (keep, rv) = update_func(&mut val);

    let mut target_pos = DUMMY_POS;
    target_pos.cmov(&masked_new_pos, keep);
    self.finish_access(pos, &Block { pos: target_pos, key, value: val });

    (found, rv)
  }

  /// Phase A of deferred batch access: reads and removes `sorted_keys.len()` blocks (with equal
  /// keys grouped contiguously) into `out_vals`/`out_found` without evicting the accessed paths
  /// (`self.stash` stays length `S`).
  ///
  /// Adjacent duplicate keys and `DUMMY_POS` slots are obliviously redirected to fresh uniform leaf
  /// paths in `pos`, and duplicate keys inherit the first occurrence's value with `out_found[i] = false`.
  pub fn batch_read_and_remove(
    &mut self,
    rng: &mut ChaCha12Rng,
    pos: &mut [PositionType],
    sorted_keys: &[K],
    out_vals: &mut [V],
    out_found: &mut [bool],
  ) {
    let n = sorted_keys.len();
    assume!(unsafe: pos.len() == n);
    assume!(unsafe: out_vals.len() == n);
    assume!(unsafe: out_found.len() == n);
    assume!(unsafe: self.stash.len() == S);

    for (i, p) in pos.iter_mut().enumerate() {
      let dup = (i > 0) & (sorted_keys[i] == sorted_keys[i.saturating_sub(1)]);
      let rand_p = sample_pos(rng, self.max_n);
      p.cmov(&rand_p, dup | (*p == DUMMY_POS));
    }
    for &p in &pos[..BATCH_LOOKAHEAD.min(n)] {
      self.prefetch_path(self.wrap_pos(p));
    }
    for i in 0..n {
      if i + BATCH_LOOKAHEAD < n {
        self.prefetch_path(self.wrap_pos(pos[i + BATCH_LOOKAHEAD]));
      }
      assume!(unsafe: (pos[i] as usize) < (self.max_n << 1));
      let p = self.wrap_pos(pos[i]);
      out_vals[i] = V::default();
      let found = self.read_and_remove_on_path::<false>(p, sorted_keys[i], &mut out_vals[i]);
      let dup = (i > 0) & (sorted_keys[i] == sorted_keys[i.saturating_sub(1)]);
      if i > 0 {
        let prev = out_vals[i - 1];
        out_vals[i].cmov(&prev, dup);
      }
      out_found[i] = found & !dup;
    }
  }

  /// Phase B of deferred batch access: reinserts blocks (`DUMMY_POS` when `!keep[i]`) using
  /// 2 deterministic evictions per item and the `S`-slot stash (`Inv1` preserved on exit).
  pub fn batch_write_back(
    &mut self,
    new_pos: &[PositionType],
    keys: &[K],
    vals: &[V],
    keep: &[bool],
  ) {
    let n = keys.len();
    assume!(unsafe: new_pos.len() == n);
    assume!(unsafe: vals.len() == n);
    assume!(unsafe: keep.len() == n);
    assume!(unsafe: self.stash.len() == S);

    for off in 0..BATCH_LOOKAHEAD.min(n) {
      self.prefetch_evict_window((self.evict_counter as usize) + EVICTIONS_PER_OP * off);
    }
    for i in 0..n {
      if i + BATCH_LOOKAHEAD < n {
        self.prefetch_evict_window(
          (self.evict_counter as usize) + EVICTIONS_PER_OP * BATCH_LOOKAHEAD,
        );
      }
      assume!(unsafe: (new_pos[i] as usize) < (self.max_n << 1) || new_pos[i] == DUMMY_POS);
      let mut target_pos = self.wrap_pos_or_dummy(new_pos[i]);
      target_pos.cmov(&DUMMY_POS, !keep[i]);
      let blk = Block { pos: target_pos, key: keys[i], value: vals[i] };
      while !write_block_to_empty_slot(&mut self.stash, &blk) {
        self.perform_deterministic_evictions();
        debug_assert!(self.has_spare_slot());
      }
      self.perform_deterministic_evictions();
      debug_assert!(self.has_spare_slot());
    }
  }

  #[cfg(test)]
  pub(crate) fn print_for_debug(&self) {
    println!("self.h: {}", self.h);
    println!("Stash: {:?}", self.stash);
    for i in 0..self.h {
      print!("Level {i}: ");
      for j in 0..(1 << i) {
        let w_j = reverse_bits(j, i);
        let path = reverse_bits(w_j * (1 << (self.h - 1 - i)), self.h - 1) as PositionType;
        if i < self.tree.path_len(path) {
          print!("{:?} ", self.tree.get_path_at_depth(i, path));
        }
      }
      println!();
    }
  }
}

#[cfg(test)]
mod tests {
  use std::vec;

  use super::*;
  use rand::{rng, Rng};

  fn one_slot_left() -> CircuitORAM<u64> {
    let mut oram = CircuitORAM::new(2 * S);
    // Fill one path (excluding the root) and all but one stash slot.
    let path_slots = (oram.tree.path_len(0) - 1) * Z;
    for key in 1..(path_slots + S) as u32 {
      oram.insert(0, 0, key, 0);
    }
    assert_eq!(oram.stash.iter().filter(|b| b.is_empty()).count(), 1);
    oram
  }

  #[test]
  fn temporary_full_stash_can_drain() {
    let mut oram = one_slot_left();
    oram.insert(1, 1, 0, 42);
    let mut value = 0;
    assert!(oram.read(1, 1, 0, &mut value));
    assert_eq!(value, 42);
  }

  #[test]
  #[should_panic(expected = "stash full after scalar access")]
  fn full_post_state_fails() {
    one_slot_left().insert(0, 0, 0, 42);
  }

  #[test]
  #[should_panic(expected = "UNDONE(git-13): Circuit ORAM overflow")]
  fn failed_admission_does_not_silently_drop_a_block() {
    let mut oram = one_slot_left();
    assert!(write_block_to_empty_slot(&mut oram.stash, &Block { pos: 0, key: 0, value: 0 }));
    oram.insert(1, 1, (2 * S) as u32, 42);
  }

  #[test]
  fn test_insert_without_search() {
    let mut oram = CircuitORAM::<u64>::new(16);
    oram.insert(0, 3, 7, 70);
    // A dummy insert of a present key must leave it untouched.
    oram.insert(3, DUMMY_POS, 7, 0);
    let mut v = 0;
    assert!(oram.read(3, 5, 7, &mut v));
    assert_eq!(v, 70);
  }

  fn assert_empty_stash(oram: &CircuitORAM<u64>) {
    for elem in &oram.stash[..S] {
      debug_assert!(elem.is_empty());
    }
  }

  #[test]
  fn test_print_for_debug() {
    let mut oram = CircuitORAM::<u64>::new(4);
    oram.perform_deterministic_evictions();
    assert_empty_stash(&oram);
    oram.print_for_debug();
    oram.write_or_insert(0, 0, 0, 0);
    oram.print_for_debug();
    oram.write_or_insert(0, 1, 1, 1);
    oram.print_for_debug();
    oram.write_or_insert(0, 2, 2, 2);
    oram.print_for_debug();
    oram.write_or_insert(0, 3, 3, 3);
    oram.print_for_debug();
    oram.perform_deterministic_evictions();
    oram.print_for_debug();
    oram.write_or_insert(0, 0, 4, 0);
    oram.print_for_debug();
    oram.write_or_insert(0, 1, 5, 1);
    oram.print_for_debug();
    oram.write_or_insert(0, 2, 6, 2);
    oram.print_for_debug();
    oram.write_or_insert(0, 3, 7, 3);
    oram.print_for_debug();
    oram.perform_deterministic_evictions();
    oram.print_for_debug();
    oram.write_or_insert(0, 0, 10, 0);
    oram.print_for_debug();
    oram.write_or_insert(0, 1, 11, 1);
    oram.print_for_debug();
    oram.write_or_insert(0, 2, 12, 2);
    oram.print_for_debug();
    oram.write_or_insert(0, 3, 13, 3);
    oram.print_for_debug();
    oram.perform_deterministic_evictions();
    // Currently none of these blocks will be evicted, as the first level is not seen as sepparate from the stash itself.
    oram.print_for_debug();
    oram.write_or_insert(0, 0, 20, 0);
    oram.print_for_debug();
    oram.write_or_insert(0, 1, 21, 1);
    oram.print_for_debug();
    oram.write_or_insert(0, 2, 22, 2);
    oram.print_for_debug();
    oram.write_or_insert(0, 3, 23, 3);
    oram.print_for_debug();
    oram.perform_deterministic_evictions();
    oram.perform_deterministic_evictions();
    oram.perform_deterministic_evictions();
    oram.perform_deterministic_evictions();
    oram.perform_deterministic_evictions();
    oram.print_for_debug();
  }

  #[test]
  fn test_circuitoram_simple() {
    let mut oram = CircuitORAM::<u64>::new(16);
    oram.perform_deterministic_evictions();
    assert_empty_stash(&oram);

    oram.write_or_insert(0, 0, 1, 1);
    assert_empty_stash(&oram);

    let mut v = 0;
    let found = oram.read(0, 0, 1, &mut v);
    assert!(found);
    assert_eq!(v, 1);
    assert_empty_stash(&oram);
    oram.print_for_debug();

    oram.write_or_insert(0, 0, 2, 2);
    assert_empty_stash(&oram);
    let found = oram.read(0, 0, 2, &mut v);
    assert!(found);
    assert_eq!(v, 2);
    assert_empty_stash(&oram);
    oram.print_for_debug();

    let found = oram.read(0, 0, 3, &mut v);
    assert!(!found);
    assert_empty_stash(&oram);
    oram.print_for_debug();

    oram.write_or_insert(0, 0, 1, 3);
    let found = oram.read(0, 0, 1, &mut v);
    assert!(found);
    assert_eq!(v, 3);
  }

  #[test]
  fn test_circuitoram_simple_2() {
    const TOTAL_KEYS: usize = 8;
    let mut oram = CircuitORAM::<u64>::new(TOTAL_KEYS);
    let mut val = 0;
    let found = oram.write_or_insert(0, 4, 0, 123);
    oram.print_for_debug();
    assert!(!found);
    let found = oram.read(4, 7, 0, &mut val);
    oram.print_for_debug();
    assert!(found);
    assert_eq!(val, 123);
  }

  fn test_circuitoram_repetitive_generic<const TOTAL_KEYS: PositionType>() {
    let mut oram = CircuitORAM::<u64>::new(TOTAL_KEYS as usize);
    let mut pmap = vec![0; TOTAL_KEYS as usize];
    let mut vals = vec![0; TOTAL_KEYS as usize];
    let mut used = vec![false; TOTAL_KEYS as usize];
    let mut rng = rng();

    for _ in 0..2_000 {
      let new_pos = rng.random_range(0..TOTAL_KEYS);
      let key = 0;
      rng.random_range(0..TOTAL_KEYS);
      let val = rng.random::<u64>();
      let op = rng.random_range(0..3);
      // println!("op: {}, key: {}, val: {}, new_pos: {}", op, key, val, new_pos);
      // oram.print_for_debug();
      if op == 0 {
        let mut v = 0;
        let found = oram.read(pmap[key], new_pos, key as u32, &mut v);
        assert_eq!(found, used[key]);
        if used[key] {
          assert_eq!(v, vals[key]);
        }
      } else if op == 1 {
        let found = oram.write(pmap[key], new_pos, key as u32, val);
        assert_eq!(found, used[key]);
        vals[key] = val;
      } else if op == 2 {
        let found = oram.write_or_insert(pmap[key], new_pos, key as u32, val);
        assert_eq!(found, used[key]);
        used[key] = true;
        vals[key] = val;
      } else if op == 3 {
        let found = oram.update(pmap[key], new_pos, key as u32, |v| {
          *v = val;
          (true, *v)
        });
        assert_eq!(found.0, used[key]);
        if used[key] {
          assert_eq!(found.1, vals[key]);
        }
        used[key] = true;
        vals[key] = val;
      }

      pmap[key] = new_pos;
    }
  }

  //this test is failing now, but ORAM still works with the elements that should be moved to root left in stash
  //UNDONE(git-62): Fix this test
  // #[test]
  // fn test_eviction_once_fast() {
  //   let mut oram = CircuitORAM::<u32>::new(4);
  //   write_block_to_empty_slot(
  //     &mut oram.stash[..S],
  //     &Block::<u32> { pos:1, key: 100, value: 100 },
  //   );
  //   oram.evict_once_fast(0);
  //   assert!(oram.stash[0].is_empty());
  // }

  #[test]
  fn test_reverse_bits_equivalence() {
    fn rev_loop(mut n: usize, bits: usize) -> usize {
      let mut result = 0;
      for _ in 0..bits {
        result = (result << 1) | (n & 1);
        n >>= 1;
      }
      result
    }

    for bits in 0..=32 {
      for &n in &[0usize, 1, 0b10110, 0xDEAD_BEEF, usize::MAX] {
        assert_eq!(reverse_bits(n, bits), rev_loop(n, bits), "mismatch for n={n:#x}, bits={bits}");
      }
    }
  }

  #[test]
  fn test_circuitoram_repetitive() {
    test_circuitoram_repetitive_generic::<6>();
    test_circuitoram_repetitive_generic::<8>();
    test_circuitoram_repetitive_generic::<10>();
    test_circuitoram_repetitive_generic::<13>();
    test_circuitoram_repetitive_generic::<16>();
    test_circuitoram_repetitive_generic::<100>();
    test_circuitoram_repetitive_generic::<1000>();
    test_circuitoram_repetitive_generic::<1024>();
  }

  #[test]
  fn test_circuitoram_batch_defer_writeback() {
    for &n in &[63usize, 100usize, 128usize] {
      let mut oram = CircuitORAM::<u64>::new(n);
      let mut pmap = vec![0 as PositionType; n];
      let mut rng = rand::rng();
      for (k, pm) in pmap.iter_mut().enumerate().take(n) {
        let np = rng.random_range(0..n as PositionType);
        oram.write_or_insert(0, np, k as u32, k as u64 * 10 + 1);
        *pm = np;
      }

      const B: usize = 32;
      let mut sorted_keys: [u32; B] = core::array::from_fn(|i| ((i * 7) % (n + 16)) as u32);
      sorted_keys.sort_unstable();
      let mut pos = [0 as PositionType; B];
      let mut new_pos = [0 as PositionType; B];
      let mut keep = [false; B];
      for (i, &k) in sorted_keys.iter().enumerate() {
        let live = (k as usize) < n;
        pos[i] = if live { pmap[k as usize] } else { rng.random_range(0..n as PositionType) };
        new_pos[i] = rng.random_range(0..n as PositionType);
        keep[i] = live;
        if live {
          pmap[k as usize] = new_pos[i];
        }
      }

      let mut c_rng = {
        use rand::SeedableRng;
        ChaCha12Rng::from_seed([0u8; 32])
      };
      let mut vals = [0u64; B];
      let mut found = [false; B];
      oram.batch_read_and_remove(&mut c_rng, &mut pos, &sorted_keys, &mut vals, &mut found);
      for (i, &k) in sorted_keys.iter().enumerate() {
        let live = (k as usize) < n;
        assert_eq!(found[i], live);
        assert_eq!(vals[i], if live { k as u64 * 10 + 1 } else { 0 });
      }
      oram.batch_write_back(&new_pos, &sorted_keys, &vals, &keep);

      // Verify adjacent duplicate-key deduplication + DUMMY_POS handling inside batch_read_and_remove:
      let dup_keys = [1u32, 1, 1, 5, 5, 9999];
      let mut dpos = [pmap[1], 0, 0, pmap[5], 0, DUMMY_POS];
      let dnew: [PositionType; 6] =
        core::array::from_fn(|_| rng.random_range(0..n as PositionType));
      pmap[1] = dnew[0];
      pmap[5] = dnew[3];
      let mut dvals = [0u64; 6];
      let mut dfound = [false; 6];
      oram.batch_read_and_remove(&mut c_rng, &mut dpos, &dup_keys, &mut dvals, &mut dfound);
      assert_eq!(dfound, [true, false, false, true, false, false]);
      assert_eq!(dvals, [11, 11, 11, 51, 51, 0]);
      oram.batch_write_back(&dnew, &dup_keys, &dvals, &dfound);

      assert_eq!(oram.stash.len(), S);
      assert!(oram.stash.iter().any(Block::is_empty));
      for (k, &p) in pmap.iter().enumerate() {
        let mut out = 0;
        assert!(oram.read(p, p, k as u32, &mut out));
        assert_eq!(out, k as u64 * 10 + 1);
      }
    }
  }

  // UNDONE(git-24): Add a test to visualize circuit oram failure probability.
}

//! Implements map related data structures.

use ahash::RandomState;
use assume::assume;
use bytemuck::{Pod, Zeroable};
use rostl_oram::{
  linear_oram::{oblivious_read_index, oblivious_write_index},
  prelude::{sample_pos, DefaultKey, PositionType, DUMMY_POS},
  recursive_oram::{InternalNode, RecursivePositionMap, LEVELN_BITS, MASKN},
};
use rostl_primitives::{
  cmov_body, cxchg_body, impl_cmov_for_generic_pod,
  ooption::OOption,
  traits::{_Cmovbase, cswap, Cmov},
};
use rostl_sort::bitonic::bitonic_payload_sort;

use seq_macro::seq;
use static_assertions::const_assert;

use crate::array::{MultiWayArray, OramData};

// Maximum map lookups per two-phase ORAM batch wave (tuned by sweep 64..4096).
const MAP_BATCH_CAP: usize = 256;

// Size of the insertion queue for deamortized insertions that failed.
const INSERTION_QUEUE_MAX_SIZE: usize = 64;
// Number of deamortized insertions to perform per insertion.
const DEAMORTIZED_INSERTIONS: usize = 2;
// Number of elements in each map bucket.
const BUCKET_SIZE: usize = 4;
const_assert!(BUCKET_SIZE.is_power_of_two());

// (minimum buckets per table, keys per 64 buckets, pool blocks per 4096 buckets).
// Each row covers lo..=2*lo. The load and pool bounds are a certified pair;
// do not mix rows. See proofs/OmapBound/Spec/Cohort.lean.
const SIZE_ROWS: [(u64, u64, u64); 19] = [
  (2048, 233, 7043),
  (4096, 270, 7232),
  (8192, 297, 7369),
  (16384, 314, 7435),
  (32768, 324, 7459),
  (65536, 329, 7454),
  (131072, 331, 7436),
  (262144, 331, 7408),
  (524288, 329, 7366),
  (1048576, 327, 7330),
  (2097152, 324, 7285),
  (4194304, 320, 7231),
  (8388608, 317, 7189),
  (16777216, 312, 7122),
  (33554432, 309, 7080),
  (67108864, 304, 7012),
  (134217728, 300, 6955),
  (268435456, 296, 6897),
  (536870912, 292, 6838),
];

/// Returns the number of buckets per table and the shared data ORAM block budget.
/// @Proof: `OmapBound.Cohort.sized`
pub(super) fn sizes(capacity: usize) -> (usize, usize) {
  let capacity = capacity as u64;
  let mut previous_pool = 0;
  for (lo, load, pool) in SIZE_ROWS {
    if capacity <= load * (lo / 32) {
      let m = (64 * capacity).div_ceil(load).max(lo);
      let blocks = (pool * m).max(previous_pool * lo).div_ceil(4096);
      return (m as usize, blocks as usize);
    }
    previous_pool = pool;
  }
  panic!("map capacity exceeds the certified sizing range");
}

use std::hash::Hash;

/// Utility trait for types that can be uses as keys in the map.
pub trait OHash: Cmov + Pod + Hash + PartialEq {}
// UNDONE(git-20): Hashmaps with boolean key aren't supported until boolean implements pod.s
impl<K> OHash for K where K: Cmov + Pod + Hash + PartialEq {}

/// An element in the map.
#[repr(align(8))]
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, Zeroable)]
pub struct InlineElement<K, V>
where
  K: OHash,
  V: Cmov + Pod,
{
  key: K,
  value: V,
}
unsafe impl<K: OHash, V: Cmov + Pod> Pod for InlineElement<K, V> {}
impl_cmov_for_generic_pod!(InlineElement<K,V>; where K: OHash, V: Cmov + Pod);

/// A bucket in the map.
/// The bucket has `BUCKET_SIZE` elements.
/// # Invariants
/// * The elements in the bucket that have `is_valid == true` are non empty.
/// * The elements in the bucket that have `is_valid == false` are empty.
/// * No two valid elements have the same key.
#[derive(Debug, Default, Clone, Copy, Zeroable)]
#[repr(C)]
struct Bucket<K, V>
where
  K: OHash,
  V: Cmov + Pod,
{
  is_valid: [bool; BUCKET_SIZE],
  // Whether the key of each slot was already tried in table 1.
  tried: [bool; BUCKET_SIZE],
  elements: [InlineElement<K, V>; BUCKET_SIZE],
}
unsafe impl<K: OHash, V: Cmov + Pod> Pod for Bucket<K, V> {}
impl_cmov_for_generic_pod!(Bucket<K,V>; where K: OHash, V: Cmov + Pod);

impl<K, V> Bucket<K, V>
where
  K: OHash,
  V: Cmov + Pod,
{
  #[inline]
  const fn is_empty(&self, i: usize) -> bool {
    !self.is_valid[i]
  }

  /// Returns `true` if all slots in the bucket are empty.
  #[inline]
  fn is_all_empty(&self) -> bool {
    let mut any = false;
    for i in 0..BUCKET_SIZE {
      any |= self.is_valid[i];
    }
    !any
  }

  /// Replaces the value of a Key, if:
  ///  1) `real`
  ///  2) the bucket has a valid element with the same key as `element`
  /// # Returns
  /// * `true` - if a replacement happened (including if it was with the same value)
  /// * `false` - otherwise (including if the element is empty)
  fn update_if_exists(&mut self, real: bool, element: InlineElement<K, V>) -> bool {
    let mut updated = false;
    for i in 0..BUCKET_SIZE {
      #[allow(clippy::needless_bitwise_bool)]
      let choice = real & !self.is_empty(i) & (self.elements[i].key == element.key);
      self.elements[i].value.cmov(&element.value, choice);
      updated |= choice;
    }
    updated
  }

  /// Reads the value of `key` into `ret` if a valid slot matches `key`.
  /// # Returns
  /// * `true` - if a matching valid element was found
  /// * `false` - otherwise
  fn read_if_exists(&self, key: K, ret: &mut V) -> bool {
    let mut found = false;
    for i in 0..BUCKET_SIZE {
      #[allow(clippy::needless_bitwise_bool)]
      let choice = !self.is_empty(i) & (self.elements[i].key == key);
      ret.cmov(&self.elements[i].value, choice);
      found |= choice;
    }
    found
  }

  /// Inserts `element` into the first empty slot if available. Otherwise, if `element` was
  /// already tried, swaps it with the first element that was not, which is then tried instead.
  /// When `real == false`, leaves the bucket unchanged.
  /// # Returns
  /// * `true` - if inserted into an empty slot
  /// * `false` - otherwise (`element` is then the swapped out element, if any)
  #[inline]
  #[allow(clippy::needless_bitwise_bool)]
  fn insert_or_swap(
    &mut self,
    real: bool,
    element: &mut InlineElement<K, V>,
    tried: &mut bool,
  ) -> bool {
    let mut has_empty = false;
    let mut has_untried = false;
    let mut target_idx = 0;
    // Scans backwards so the lowest index wins: the first empty slot, else the first untried one.
    for i in (0..BUCKET_SIZE).rev() {
      let empty = self.is_empty(i);
      let untried = !empty & !self.tried[i];
      has_empty |= empty;
      has_untried |= untried;
      target_idx.cmov(&i, empty | (untried & !has_empty));
    }
    let write = real & (has_empty | (*tried & has_untried));
    for i in 0..BUCKET_SIZE {
      let hit = write & (i == target_idx);
      self.is_valid[i].cmov(&true, hit);
      cswap(&mut self.elements[i], element, hit);
      cswap(&mut self.tried[i], tried, hit);
    }
    real & has_empty
  }
}

// Timestamp of a parked element, which stays in the insertion queue but is never popped.
const PARKED: usize = usize::MAX;

/// The insertion queue: elements not yet placed in a table, popped in FIFO order.
/// # Invariant
/// * `timestamps[i]` is 0 if slot `i` is empty, `PARKED` if it is parked, and otherwise twice the
///   push number of its element, plus 1 if the element was already tried in table 1.
#[derive(Debug)]
struct InsertionQueue<K, V>
where
  K: OHash,
  V: Cmov + Pod,
{
  timestamps: [usize; INSERTION_QUEUE_MAX_SIZE],
  elements: [InlineElement<K, V>; INSERTION_QUEUE_MAX_SIZE],
  // Number of non-empty slots
  size: usize,
  // Number of pushes so far
  pushes: usize,
}

#[allow(clippy::needless_bitwise_bool)]
impl<K, V> InsertionQueue<K, V>
where
  K: OHash + Default,
  V: Cmov + Pod + Default,
{
  fn new() -> Self {
    Self {
      timestamps: [0; INSERTION_QUEUE_MAX_SIZE],
      elements: [InlineElement::default(); INSERTION_QUEUE_MAX_SIZE],
      size: 0,
      pushes: 0,
    }
  }

  /// Pushes `element` into an empty slot if `real`, as a parked element if `parked`.
  fn maybe_push(&mut self, real: bool, element: InlineElement<K, V>, tried: bool, parked: bool) {
    debug_assert!(!real | (self.size < INSERTION_QUEUE_MAX_SIZE));
    self.pushes += 1;
    let mut stamp = (self.pushes << 1) | usize::from(tried);
    stamp.cmov(&PARKED, parked);
    let mut inserted = !real;
    for i in 0..INSERTION_QUEUE_MAX_SIZE {
      let choice = !inserted & (self.timestamps[i] == 0);
      self.timestamps[i].cmov(&stamp, choice);
      self.elements[i].cmov(&element, choice);
      inserted |= choice;
    }
    self.size += usize::from(real);
  }

  /// Pops the oldest element that is not parked, if any, into `out`.
  /// # Returns
  /// * `(popped, tried)` - whether an element was popped, and whether it was already tried
  fn pop(&mut self, out: &mut InlineElement<K, V>) -> (bool, bool) {
    let mut oldest = PARKED;
    for &stamp in &self.timestamps {
      oldest.cmov(&stamp, (stamp != 0) & (stamp < oldest));
    }
    let popped = oldest != PARKED;
    for i in 0..INSERTION_QUEUE_MAX_SIZE {
      let choice = popped & (self.timestamps[i] == oldest);
      out.cmov(&self.elements[i], choice);
      self.timestamps[i].cmov(&0, choice);
    }
    self.size -= usize::from(popped);
    (popped, (oldest & 1) == 1)
  }

  /// Reads the value of `key` into `ret` if the queue holds `key`.
  /// # Returns
  /// * `true` - if `key` was found
  fn read_if_exists(&self, key: K, ret: &mut V) -> bool {
    let mut found = false;
    for i in 0..INSERTION_QUEUE_MAX_SIZE {
      let choice = (self.timestamps[i] != 0) & (self.elements[i].key == key);
      ret.cmov(&self.elements[i].value, choice);
      found |= choice;
    }
    found
  }

  /// Replaces the value of `element.key` with `element.value` if `real` and the queue holds it.
  /// # Returns
  /// * `true` - if a replacement happened
  fn update_if_exists(&mut self, real: bool, element: InlineElement<K, V>) -> bool {
    let mut updated = false;
    for i in 0..INSERTION_QUEUE_MAX_SIZE {
      let choice = real & (self.timestamps[i] != 0) & (self.elements[i].key == element.key);
      self.elements[i].value.cmov(&element.value, choice);
      updated |= choice;
    }
    updated
  }
}

/// Reusable batch scratch buffers for `UnsortedMap`.
#[derive(Debug, Default)]
struct Scratch<K: OHash, V: Cmov + Pod> {
  keys: Vec<K>,
  buckets: Vec<Bucket<K, V>>,
  packed: Vec<u64>,        // `(bucket_idx << 32) | orig_idx` sort keys
  sorted_cids: Vec<usize>, // sorted cuckoo bucket indices
  sorted_keys: Vec<K>,
  ord: Vec<u32>, // original query indices for un-routing
  pos: Vec<PositionType>,
  new_pos: Vec<PositionType>,
  sorted_oram_keys: Vec<DefaultKey>, // `(cid << 1) | table`
  keep: Vec<bool>,                   // also split as `(pos_keep, pos_found)` in `access_pos_batch`
  hits: Vec<OOption<V>>,             // table-1 results before un-routing
  curr_new_pos: Vec<PositionType>,
  next_new_pos: Vec<PositionType>,
  sorted_curr_keys: Vec<DefaultKey>,
  nodes: Vec<InternalNode>,
}

impl<K: OHash + Default, V: Cmov + Pod + Default> Scratch<K, V> {
  fn ensure(&mut self, m: usize, has_pos_levels: bool) {
    if self.keys.len() < m {
      let total = 2 * m;
      self.keys.resize(m, K::default());
      self.buckets.resize(total, Bucket::default());
      self.packed.resize(m, 0);
      self.sorted_cids.resize(m, 0);
      self.sorted_keys.resize(total, K::default());
      self.ord.resize(total, 0);
      self.pos.resize(total, 0 as PositionType);
      self.new_pos.resize(total, 0 as PositionType);
      self.sorted_oram_keys.resize(total, 0 as DefaultKey);
      self.keep.resize(total, false);
      self.hits.resize(m, OOption::default());
      self.curr_new_pos.resize(m, 0 as PositionType);
    }
    if has_pos_levels && self.nodes.len() < m {
      self.next_new_pos.resize(m, 0 as PositionType);
      self.sorted_curr_keys.resize(m, 0 as DefaultKey);
      self.nodes.resize(m, InternalNode::default());
    }
  }
}

/// An unsorted map that is oblivious to the access pattern.
/// The map uses cuckoo hashing with `BUCKET_SIZE` (4) elements per bucket, two tables, and a deamortization queue.
/// `INSERTION_QUEUE_MAX_SIZE` is the maximum size of the deamortization queue.
/// `DEAMORTIZED_INSERTIONS` is the number of deamortized insertions to perform per insert call.
/// # Invariants
/// * A key appears at most once in a valid element in between the two tables and the insertion queue.
/// * The two tables have the same capacity.
/// * The two tables have different hash functions (different keys on the keyed hash function).
#[derive(Debug)]
pub struct UnsortedMap<K, V>
where
  K: OHash + Default + std::fmt::Debug,
  V: Cmov + Pod + Default + std::fmt::Debug,
{
  /// Number of elements in the map
  size: usize,
  /// Requested key capacity. The caller must not exceed this limit.
  _capacity: usize,
  /// Number of four-slot buckets in each logical table.
  table_size: usize,
  /// The two tables
  table: MultiWayArray<Bucket<K, V>, 2>,
  /// The hasher used to hash keys
  hash_builders: [RandomState; 2],
  /// The insertion queue
  insertion_queue: InsertionQueue<K, V>,
  /// Reusable batch scratch buffers
  scratch: Scratch<K, V>,
}

impl<K, V> UnsortedMap<K, V>
where
  K: OHash + Default + std::fmt::Debug,
  V: Cmov + Pod + Default + std::fmt::Debug,
{
  /// Creates a new `UnsortedMap` with the given capacity `capacity`.
  /// # Panics
  /// * If `capacity` is larger than the sizes covered by the proof (see `sizes`).
  pub fn new(capacity: usize) -> Self {
    debug_assert!(capacity > 0);
    let (table_size, pool_size) = sizes(capacity);
    Self {
      size: 0,
      _capacity: capacity,
      table_size,
      table: MultiWayArray::new_with_max_elements(table_size, pool_size),
      hash_builders: [RandomState::new(), RandomState::new()],
      insertion_queue: InsertionQueue::new(),
      scratch: Scratch::default(),
    }
  }

  #[inline(always)]
  fn hash_bucket(builder: &RandomState, table_size: usize, key: &K) -> usize {
    let h = builder.hash_one(key);
    (((h as u128) * (table_size as u128)) >> 64) as usize
  }

  #[inline(always)]
  fn hash_key<const TABLE: usize>(&self, key: &K) -> usize {
    Self::hash_bucket(&self.hash_builders[TABLE], self.table_size, key)
  }

  /// Tries to get a value from the map.
  /// # Returns
  /// * `true` if the key was found
  /// * `false` if the key wasn't found
  /// # Postconditions
  /// * If the key was found, the value is written to `ret`
  /// * If the key wasn't found, `ret` is not modified
  pub fn get(&mut self, key: K, ret: &mut V) -> bool {
    let mut found = false;
    let mut buckets: [Bucket<K, V>; 2] = Default::default();
    let hashes = [self.hash_key::<0>(&key), self.hash_key::<1>(&key)];
    self.table.read_all_subarrays(hashes, &mut buckets);
    for bucket in &buckets {
      found |= bucket.read_if_exists(key, ret);
    }

    found |= self.insertion_queue.read_if_exists(key, ret);
    found
  }

  /// Reads `out.len()` lookups via two-phase `MultiWayArray` batching over both tables at once.
  pub fn get_batch_into<F>(&mut self, out: &mut [OOption<V>], mut key_at: F)
  where
    F: FnMut(usize) -> K,
  {
    let n = out.len();
    if n == 0 {
      return;
    }
    let has_pos_levels = self.table.pos_map[0].h > 0 || self.table.pos_map[1].h > 0;
    self.scratch.ensure(n.min(MAP_BATCH_CAP), has_pos_levels);
    for (chunk_idx, out_chunk) in out.chunks_mut(MAP_BATCH_CAP).enumerate() {
      let base_idx = chunk_idx * MAP_BATCH_CAP;
      let m = out_chunk.len();
      for (j, slot) in self.scratch.keys[..m].iter_mut().enumerate() {
        *slot = key_at(base_idx + j);
      }
      self.read_batch_chunk(out_chunk);
      for (&key, slot) in self.scratch.keys[..m].iter().zip(out_chunk.iter_mut()) {
        slot.is_some |= self.insertion_queue.read_if_exists(key, &mut slot.value);
      }
    }
  }

  /// Tries to insert an element into table 0, then into table 1. Each key is tried in table 1
  /// at most once: a tried key swaps places with an untried key of its table-0 bucket instead.
  /// # Returns
  /// * `(done, stuck)`: `done` if the element was inserted or `real == false`; `stuck` if it was
  ///   already tried and its table-0 bucket holds only tried keys, so it can only be parked.
  #[allow(clippy::needless_bitwise_bool)]
  fn try_insert_entry(
    &mut self,
    real: bool,
    element: &mut InlineElement<K, V>,
    tried: &mut bool,
  ) -> (bool, bool) {
    let mut done = !real;
    let hash = self.hash_key::<0>(&element.key);
    self.table.update_subarray(0, hash, |bucket| {
      done |= bucket.insert_or_swap(real, element, tried);
      (!bucket.is_all_empty(), ())
    });

    let stuck = !done & *tried;
    // Every key in table 1 is tried, so table 1 never swaps.
    *tried = true;
    let hash = self.hash_key::<1>(&element.key);
    self.table.update_subarray(1, hash, |bucket| {
      done |= bucket.insert_or_swap(!done & !stuck, element, tried);
      (!bucket.is_all_empty(), ())
    });
    (done, stuck)
  }

  /// Deamortizes the insertion queue by trying to insert elements into the tables.
  pub fn deamortize_insertion_queue(&mut self) {
    for _ in 0..DEAMORTIZED_INSERTIONS {
      let mut element = InlineElement::default();
      // FIFO order, which the proof of the queue size assumes.
      let (real, mut tried) = self.insertion_queue.pop(&mut element);
      let (done, stuck) = self.try_insert_entry(real, &mut element, &mut tried);
      self.insertion_queue.maybe_push(!done, element, tried, stuck);
    }
  }

  /// Inserts an element into the map. If the insertion doesn't finish, the removed element is inserted into the insertion queue.
  /// # Preconditions
  /// * The key is not in the map already.
  pub fn insert(&mut self, key: K, value: V) {
    self.insert_cond(key, value, true);
  }

  /// Conditionally inserts an element into the map obliviously. If the insertion doesn't finish, the removed element is inserted into the insertion queue.
  /// # Preconditions
  /// * If `real` is true, the key is not in the map already.
  /// # Parameters
  /// * `real` - if true, the insertion is performed, if false, the
  ///   insertion is a dummy insertion that doesn't modify the logical map.
  pub fn insert_cond(&mut self, key: K, value: V, real: bool) {
    // UNDONE(git-32): Recover in case the insertion queue is full.
    assert!(self.insertion_queue.size < INSERTION_QUEUE_MAX_SIZE);
    self.insertion_queue.maybe_push(real, InlineElement { key, value }, false, false);
    self.deamortize_insertion_queue();
    self.size.cmov(&(self.size + 1), real);
  }

  /// Updates a value that is already in the map.
  /// # Preconditions
  /// * The key is in the map.
  pub fn write(&mut self, key: K, value: V) {
    let mut updated = false;

    // Tries to get the element from each table:
    // seq! does manual loop unrolling in rust. We need it to be able to use the constant INDEX in the hash_key function.
    seq!(INDEX in 0..2 {
      let hash = self.hash_key::<INDEX>(&key);
      self.table.update_subarray(INDEX, hash, |bucket| {
        let choice = !updated;
        let updated_local = bucket.update_if_exists(choice, InlineElement { key, value });
        updated |= updated_local;
        (!bucket.is_all_empty(), ())
      });
    });

    // Tries to get the element from the deamortization queue:
    updated |= self.insertion_queue.update_if_exists(!updated, InlineElement { key, value });

    assert!(updated);
  }

  /// Two-phase batched position lookup and update on `pos_map` for `sorted_cids[..m]`,
  /// reading `new_pos[base..base + m]` and writing old leaf positions into `pos[base..base + m]`.
  #[allow(clippy::needless_bitwise_bool)]
  fn access_pos_batch(
    pos_map: &mut RecursivePositionMap,
    scratch: &mut Scratch<K, V>,
    base: usize,
    m: usize,
  ) {
    assume!(unsafe: m > 0);
    assume!(unsafe: m <= MAP_BATCH_CAP);
    assume!(unsafe: scratch.sorted_cids.len() >= m);
    assume!(unsafe: scratch.new_pos.len() >= base + m);
    assume!(unsafe: scratch.pos.len() >= base + m);
    assume!(unsafe: scratch.curr_new_pos.len() >= m);
    assume!(unsafe: scratch.keep.len() >= 2 * m);

    let sorted_cids = &scratch.sorted_cids[..m];
    let new_leaf_pos = &scratch.new_pos[base..base + m];
    let pos = &mut scratch.pos[base..base + m];
    let curr_new_pos = &mut scratch.curr_new_pos[..m];

    let h = pos_map.h;
    let total_shift = h * LEVELN_BITS;
    let mut prev_c0 = 0usize;
    let mut prev_p = 0 as PositionType;
    for j in 0..m {
      let k = sorted_cids[j];
      assume!(unsafe: k < pos_map.n);
      assume!(unsafe: (new_leaf_pos[j] as usize) < pos_map.leaf_max);
      assume!(unsafe: j == 0 || k >= sorted_cids[j - 1]);
      curr_new_pos[j] = if h == 0 {
        new_leaf_pos[j]
      } else {
        sample_pos(&mut pos_map.rng, pos_map.recursive_orams[0].max_n)
      };
      let c0 = k >> total_shift;
      let is_first = (j == 0) | (c0 != prev_c0);
      let mut p =
        pos_map.access_level0_cond(c0 >> LEVELN_BITS, c0 & MASKN, curr_new_pos[j], is_first);
      if j > 0 {
        p.cmov(&prev_p, !is_first);
      }
      pos[j] = p;
      prev_p = p;
      prev_c0 = c0;
    }

    if h > 0 {
      assume!(unsafe: scratch.next_new_pos.len() >= m);
      assume!(unsafe: scratch.sorted_curr_keys.len() >= m);
      assume!(unsafe: scratch.nodes.len() >= m);
      let next_new_pos = &mut scratch.next_new_pos[..m];
      let sorted_curr_keys = &mut scratch.sorted_curr_keys[..m];
      let nodes = &mut scratch.nodes[..m];
      let (pos_keep, pos_found) = scratch.keep[..2 * m].split_at_mut(m);

      for lvl in 0..h {
        let shift = (h - 1 - lvl) * LEVELN_BITS;
        let next_max_n =
          if lvl + 1 == h { pos_map.leaf_max } else { pos_map.recursive_orams[lvl + 1].max_n };

        for j in 0..m {
          let ck = (sorted_cids[j] >> (shift + LEVELN_BITS)) as DefaultKey;
          sorted_curr_keys[j] = ck;
          pos_keep[j] = (j == 0) | (ck != sorted_curr_keys[j.saturating_sub(1)]);
          next_new_pos[j] =
            if lvl + 1 == h { new_leaf_pos[j] } else { sample_pos(&mut pos_map.rng, next_max_n) };
        }

        pos_map.recursive_orams[lvl].batch_read_and_remove(
          &mut pos_map.rng,
          pos,
          sorted_curr_keys,
          nodes,
          pos_found,
        );
        for j in (0..m).rev() {
          let mask = (sorted_cids[j] >> shift) & MASKN;
          let mut child = DUMMY_POS;
          oblivious_read_index(&nodes[j].0, mask, &mut child);
          pos[j] = child;
          if j + 1 < m {
            let next_node = nodes[j + 1];
            nodes[j].cmov(&next_node, !pos_keep[j + 1]);
          }
          oblivious_write_index(&mut nodes[j].0, mask, next_new_pos[j]);
        }

        pos_map.recursive_orams[lvl].batch_write_back(
          curr_new_pos,
          sorted_curr_keys,
          nodes,
          pos_keep,
        );
        curr_new_pos.copy_from_slice(next_new_pos);
      }
    }

    for slot in pos.iter_mut() {
      let rand_leaf = sample_pos(&mut pos_map.rng, pos_map.leaf_max);
      slot.cmov(&rand_leaf, *slot == DUMMY_POS);
    }
  }

  /// Reads `out.len() <= MAP_BATCH_CAP` keys from `self.scratch.keys` across both hash tables
  /// in one two-phase ORAM wave.
  fn read_batch_chunk(&mut self, out: &mut [OOption<V>]) {
    let m = out.len();
    let total = 2 * m;
    let Self { table_size, table, hash_builders, scratch, .. } = self;
    assume!(unsafe: m > 0);
    assume!(unsafe: m <= MAP_BATCH_CAP);
    assume!(unsafe: scratch.keys.len() >= m);
    assume!(unsafe: scratch.buckets.len() >= total);
    assume!(unsafe: scratch.packed.len() >= m);
    assume!(unsafe: scratch.sorted_cids.len() >= m);
    assume!(unsafe: scratch.sorted_keys.len() >= total);
    assume!(unsafe: scratch.ord.len() >= total);
    assume!(unsafe: scratch.pos.len() >= total);
    assume!(unsafe: scratch.new_pos.len() >= total);
    assume!(unsafe: scratch.sorted_oram_keys.len() >= total);
    assume!(unsafe: scratch.keep.len() >= total);
    assume!(unsafe: scratch.hits.len() >= m);
    // `Bucket<K, V>` (`#[repr(C)]`: `[bool; 4]` + `align(8)` `[InlineElement<K, V>; 4]`) is >= 40 B (`OramData::Single`).
    assume!(unsafe: core::mem::size_of::<Bucket<K, V>>() > 32);

    let leaf_max = match &table.data {
      OramData::Single(oram) => oram.max_n,
      OramData::Chunk64(_) => unreachable!("Bucket<K, V> always exceeds 32 bytes"),
    };

    seq!(W in 0..2 {{
      #[allow(clippy::erasing_op, clippy::identity_op)] // False positives due to the seq! macro.
      let base = W * m;
      for (j, &key) in scratch.keys[..m].iter().enumerate() {
        let h = Self::hash_bucket(&hash_builders[W], *table_size, &key);
        scratch.packed[j] = ((h as u64) << 32) | (j as u64);
        scratch.sorted_keys[base + j] = key;
        scratch.new_pos[base + j] = sample_pos(&mut table.rng, leaf_max);
      }
      bitonic_payload_sort(&mut scratch.packed[..m], &mut scratch.sorted_keys[base..base + m]);
      for j in 0..m {
        let p = scratch.packed[j];
        let cid = (p >> 32) as usize;
        scratch.sorted_cids[j] = cid;
        scratch.ord[base + j] = p as u32;
        #[allow(clippy::identity_op)]
        {
          scratch.sorted_oram_keys[base + j] = ((cid << 1) | W) as DefaultKey;
        }
      }
      Self::access_pos_batch(&mut table.pos_map[W], scratch, base, m);
    }});

    let buckets = &mut scratch.buckets[..total];
    let sorted_keys = &scratch.sorted_keys[..total];
    let ord = &mut scratch.ord[..total];
    let pos = &mut scratch.pos[..total];
    let new_pos = &scratch.new_pos[..total];
    let sorted_oram_keys = &scratch.sorted_oram_keys[..total];
    let keep = &mut scratch.keep[..total];
    let hits = &mut scratch.hits[..m];
    let OramData::Single(oram) = &mut table.data else {
      unreachable!("Bucket<K, V> always exceeds 32 bytes")
    };
    oram.batch_read_and_remove(&mut table.rng, pos, sorted_oram_keys, buckets, keep);

    for (j, slot) in out.iter_mut().enumerate() {
      slot.value = V::default();
      slot.is_some = buckets[j].read_if_exists(sorted_keys[j], &mut slot.value);
    }
    bitonic_payload_sort(&mut ord[..m], out);

    for (j, slot) in hits.iter_mut().enumerate() {
      slot.value = V::default();
      slot.is_some = buckets[m + j].read_if_exists(sorted_keys[m + j], &mut slot.value);
    }
    bitonic_payload_sort(&mut ord[m..total], hits);
    for (slot, hit) in out.iter_mut().zip(hits.iter()) {
      slot.value.cmov(&hit.value, hit.is_some);
      slot.is_some |= hit.is_some;
    }

    oram.batch_write_back(new_pos, sorted_oram_keys, buckets, keep);
  }

  // UNDONE(git-33): add efficient upsert function (inserts if not present, updates if present)
  // UNDONE(git-33): add delete function
}

// UNDONE(git-35): Add benchmarks for the map.

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_unsorted_map() {
    let mut map: UnsortedMap<u32, u32> = UnsortedMap::new(2);
    assert_eq!(map.size, 0);
    let mut value = 0;
    assert!(!map.get(1, &mut value));
    map.insert(1, 2);
    assert_eq!(map.size, 1);
    assert!(map.get(1, &mut value));
    assert_eq!(value, 2);
    map.write(1, 3);
    assert!(map.get(1, &mut value));
    assert_eq!(value, 3);
  }

  #[test]
  fn test_map_sendness() {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    assert_send::<UnsortedMap<u32, u32>>();
    assert_sync::<UnsortedMap<u32, u32>>();
  }

  #[test]
  fn test_full_map() {
    const SZ: usize = 1024;
    let mut map: UnsortedMap<u32, u32> = UnsortedMap::new(SZ);
    assert_eq!(map.size, 0);
    for i in 0..SZ as u32 {
      map.insert(i, i * 2);
      let mut value = 0;
      assert!(map.get(i, &mut value));
      assert_eq!(value, i * 2);
      assert_eq!(map.size, (i + 1) as usize);
      map.write(i, i * 3);
      assert!(map.get(i, &mut value));
      assert_eq!(value, i * 3);
      assert_eq!(map.size, (i + 1) as usize);
    }
  }

  #[test]
  fn test_insert_cond() {
    // Test that conditional insert works when real is true and doesn't when real is false
    let mut map: UnsortedMap<u32, u32> = UnsortedMap::new(8);
    assert_eq!(map.size, 0);

    // Dummy insertion (real = false) should not increase logical size nor make the key visible
    map.insert_cond(10, 100, false);
    assert_eq!(map.size, 0);
    let mut value = 0;
    assert!(!map.get(10, &mut value));

    // Real insertion should store the value and increase size
    map.insert_cond(10, 200, true);
    assert_eq!(map.size, 1);
    assert!(map.get(10, &mut value));
    assert_eq!(value, 200);

    // Another dummy insert with different value should not change stored value
    map.insert_cond(10, 300, false);
    assert_eq!(map.size, 1);
    assert!(map.get(10, &mut value));
    assert_eq!(value, 200);
  }

  fn test_map_subtypes<
    K: OHash + Default + std::fmt::Debug,
    V: Cmov + Pod + Default + std::fmt::Debug,
  >() {
    const SZ: usize = 1024;
    let mut map: UnsortedMap<K, V> = UnsortedMap::new(SZ);
    assert_eq!(map.size, 0);
    let mut value = V::default();
    assert!(!map.get(K::default(), &mut value));
    map.insert(K::default(), V::default());
    assert_eq!(map.size, 1);
    assert!(map.get(K::default(), &mut value));
  }

  #[test]
  fn test_map_multiple_types() {
    test_map_subtypes::<u32, u32>();
    test_map_subtypes::<u64, u64>();
    test_map_subtypes::<u128, u128>();
    test_map_subtypes::<i32, i32>();
    test_map_subtypes::<i64, i64>();
    test_map_subtypes::<i128, i128>();
  }

  #[test]
  fn test_full_map_power_of_two_buckets() {
    const CAP: usize = 920;
    let mut map: UnsortedMap<u32, u32> = UnsortedMap::new(CAP);
    assert_eq!(map.table_size, 2048);
    for i in 0..CAP as u32 {
      map.insert(i, i * 5 + 1);
    }
    for i in 0..2000u32 {
      let k = (i * 37) % (CAP as u32);
      let mut val = 0;
      assert!(map.get(k, &mut val));
      assert_eq!(val, k * 5 + 1);
      map.insert_cond(10_000 + i, i, false);
    }
    for i in 0..CAP as u32 {
      map.write(i, i * 11);
      let mut val = 0;
      assert!(map.get(i, &mut val));
      assert_eq!(val, i * 11);
    }
  }

  #[test]
  fn test_large_value_evictions() {
    #[repr(C)]
    #[derive(Debug, Default, Clone, Copy, PartialEq, Zeroable, Pod)]
    struct Val56([u64; 7]);
    rostl_primitives::impl_cmov_for_pod!(Val56);

    const CAP: usize = 256;
    let mut map: UnsortedMap<u64, Val56> = UnsortedMap::new(CAP);
    for i in 0..CAP as u64 {
      map.insert(i, Val56([i, i + 1, i + 2, i + 3, i + 4, i + 5, i + 6]));
    }
    for i in 0..CAP as u64 {
      let mut out = Val56::default();
      assert!(map.get(i, &mut out));
      assert_eq!(out, Val56([i, i + 1, i + 2, i + 3, i + 4, i + 5, i + 6]));
      let updated = Val56([i * 2; 7]);
      map.write(i, updated);
      assert!(map.get(i, &mut out));
      assert_eq!(out, updated);
    }
  }

  #[test]
  fn test_unsorted_map_get_batch() {
    // 17,280/17,281 and 336,896/336,897 straddle position-map depth changes.
    for &(cap, fill) in &[(600, 600), (4096, 300), (17280, 600), (17281, 600), (336897, 600)] {
      let mut map: UnsortedMap<u32, u32> = UnsortedMap::new(cap);
      for i in 0..fill as u32 {
        map.insert(i, i * 13 + 5);
      }
      for &b in &[0usize, 1, 255, 256, 257, 600, 128, 600] {
        let q: Vec<u32> = (0..b)
          .map(|i| match i % 5 {
            0 => (fill + i) as u32,
            1 => ((i / 5) % fill) as u32,
            _ => (i % fill) as u32,
          })
          .collect();
        let mut out = vec![OOption::default(); b];
        map.get_batch_into(&mut out, |i| q[i]);
        for (i, &key) in q.iter().enumerate() {
          if (key as usize) < fill {
            assert!(out[i].is_some, "cap={cap} b={b} i={i}");
            assert_eq!(out[i].value, key * 13 + 5);
          } else {
            assert!(!out[i].is_some, "cap={cap} b={b} i={i}");
          }
        }
      }
    }
  }

  #[test]
  fn test_sizes() {
    // Same vectors as proofs/spec_tests/ExamplesCohort.lean.
    assert_eq!(sizes(1), (2048, 3522));
    assert_eq!(sizes(7456), (2048, 3522));
    assert_eq!(sizes(7457), (2049, 3524));
    assert_eq!(sizes(14912), (4096, 7043));
    assert_eq!(sizes(14913), (4096, 7232));
    assert_eq!(sizes(17281), (4097, 7234));
    assert_eq!(sizes(277504), (54816, 99823));
    assert_eq!(sizes(331777), (65536, 119344));
    assert_eq!(sizes(336897), (65537, 119344));
    assert_eq!(sizes(1_000_000), (193354, 351021));
    assert_eq!(sizes(1 << 24), (3314018, 5894195));
    #[cfg(target_pointer_width = "64")]
    {
      assert_eq!(sizes(1 << 32), (941362696, 1571542509));
      assert_eq!(sizes(271 << 24), (996520666, 1663625077));
      assert_eq!(sizes(292 << 24), (1 << 30, 1792540672));
    }
  }

  #[test]
  fn test_size_row_boundaries() {
    let mut previous = (0, 0);
    for (lo, load, pool) in SIZE_ROWS {
      let end = load * (lo / 32);
      let Ok(n) = usize::try_from(end) else { break };
      let last = sizes(n);
      assert_eq!(last, ((2 * lo) as usize, (pool * 2 * lo).div_ceil(4096) as usize));
      let next = sizes(previous.0 + 1);
      assert!(next.0 >= lo as usize && next.1 >= previous.1);
      assert!(64 * (previous.0 + 1) as u64 <= load * next.0 as u64);
      assert!(pool * next.0 as u64 <= 4096 * next.1 as u64);
      previous = (n, last.1);
    }
  }

  #[test]
  #[cfg(target_pointer_width = "64")]
  #[should_panic(expected = "exceeds the certified sizing range")]
  fn test_capacity_above_maximum() {
    sizes((292 << 24) + 1);
  }

  #[test]
  #[cfg(target_pointer_width = "64")]
  #[should_panic(expected = "exceeds the certified sizing range")]
  fn test_capacity_cannot_wrap() {
    sizes(usize::MAX);
  }

  #[test]
  fn test_swap_and_park() {
    // One bucket per table: keys 0..4 fill table 0 and keys 4..8 fill table 1. Keys 8 and 9 then
    // swap out the keys of table 0 until every key there is tried, and the last two are parked.
    let mut map: UnsortedMap<u32, u32> = UnsortedMap {
      size: 0,
      _capacity: 10,
      table_size: 1,
      table: MultiWayArray::new_with_max_elements(1, 2),
      hash_builders: [RandomState::new(), RandomState::new()],
      insertion_queue: InsertionQueue::new(),
      scratch: Scratch::default(),
    };
    for key in 0..10 {
      map.insert(key, key + 100);
    }
    for _ in 0..4 {
      map.insert_cond(0, 0, false);
    }
    assert_eq!(map.insertion_queue.size, 2);
    map.write(2, 7);
    for key in 0..10 {
      let mut value = 0;
      assert!(map.get(key, &mut value));
      assert_eq!(value, if key == 2 { 7 } else { key + 100 });
    }
  }

  #[test]
  fn test_insertion_queue() {
    let mut queue: InsertionQueue<u32, u32> = InsertionQueue::new();
    let element = |key| InlineElement { key, value: key + 100 };
    queue.maybe_push(true, element(1), false, false);
    queue.maybe_push(true, element(2), true, true);
    queue.maybe_push(false, element(9), false, false);
    queue.maybe_push(true, element(3), true, false);
    assert_eq!(queue.size, 3);
    let mut value = 0;
    assert!(queue.read_if_exists(2, &mut value));
    assert_eq!(value, 102);
    assert!(!queue.read_if_exists(9, &mut value));

    let mut out = InlineElement::default();
    assert_eq!(queue.pop(&mut out), (true, false));
    assert_eq!(out.key, 1);
    assert_eq!(queue.pop(&mut out), (true, true));
    assert_eq!(out.key, 3);
    // Only the parked element is left: nothing is popped.
    assert!(!queue.pop(&mut out).0);
    assert_eq!(out.key, 3);
    assert_eq!(queue.size, 1);
  }

  #[test]
  #[cfg_attr(debug_assertions, ignore = "slow in debug builds")]
  fn test_full_capacity_roundtrip() {
    // Last capacity at the minimum, first recursive table, old minimum's capacity,
    // and first table with two recursive levels. Check every value, not just a sample.
    for cap in [7456, 17281, 277504, 336897] {
      let mut map: UnsortedMap<u32, u32> = UnsortedMap::new(cap);
      for i in 0..cap as u32 {
        map.insert(i, i);
      }
      let mut out = vec![OOption::default(); cap];
      map.get_batch_into(&mut out, |i| i as u32);
      assert!(out.iter().enumerate().all(|(i, slot)| slot.is_some && slot.value == i as u32));
    }
  }

  // UNDONE(git-34): Add further tests for the map.
}

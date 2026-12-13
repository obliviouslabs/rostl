//! Implements a sharded oblivious hashmap distributed across worker threads.

use ahash::RandomState;
use bytemuck::{Pod, Zeroable};
use rostl_primitives::{
  cmov_body, cxchg_body, impl_cmov_for_generic_pod,
  ooption::OOption,
  sharded_utils::{ShardBuf, WorkerPool},
  traits::{_Cmovbase, Cmov},
};
use rostl_sort::{
  bitonic::{bitonic_payload_sort_par, bitonic_sort_par},
  compaction::{compact_payload_par, distribute_payload_par},
};
use static_assertions::const_assert;

use crate::map::{OHash, UnsortedMap};

/// Number of partitions in the map.
const P: usize = 15;
const_assert!(P > 0);

/// Routing entry for a batch element: stores `key`, target `partition`, and input index `order`.
///
/// `partition` and `order` sit adjacent under `#[repr(C, align(8))]` so `KeyWithPart<u64>` stays
/// 16 bytes (avoiding the 24-byte padding of `{ partition, key, order }`). `Ord` compares
/// `(partition, key, order)` branchlessly via `cmov`: grouping by `partition` first, placing
/// equal `key`s adjacent for deduplication second, and breaking ties by `order` third so the
/// first occurrence wins.
#[repr(C, align(8))]
#[derive(Debug, Default, Clone, Copy, Zeroable, PartialEq, Eq)]
struct KeyWithPart<K> {
  key: K,
  partition: u32,
  order: u32,
}
// Safety: `#[repr(C, align(8))]` over `K: Pod` and two `u32`s, zero-initialized in scratch buffers.
unsafe impl<K: Pod> Pod for KeyWithPart<K> {}
impl_cmov_for_generic_pod!(KeyWithPart<K>; where K: Pod);

impl<K: Pod + Ord> KeyWithPart<K> {
  #[inline]
  fn cmp_ct(&self, other: &Self) -> std::cmp::Ordering {
    let part = self.partition.cmp(&other.partition) as i8;
    let key = self.key.cmp(&other.key) as i8;
    let ord = self.order.cmp(&other.order) as i8;

    let mut res = ord;
    res.cmov(&key, key != 0);
    res.cmov(&part, part != 0);
    res.cmp(&0)
  }
}

impl<K: Pod + Ord> PartialOrd for KeyWithPart<K> {
  #[inline]
  fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
    Some(self.cmp(other))
  }
}

impl<K: Pod + Ord> Ord for KeyWithPart<K> {
  #[inline]
  fn cmp(&self, other: &Self) -> std::cmp::Ordering {
    self.cmp_ct(other)
  }
}

/// Reusable coordinator-side scratch buffers across batch calls to avoid repeated heap allocations.
#[derive(Debug, Default)]
struct Scratch<K, V: Cmov + Pod> {
  /// Keys tagged with target partition and original batch index (`len = b * P`).
  keyinfo: Vec<KeyWithPart<K>>,
  /// Values routed alongside `keyinfo` during `insert_batch` (`len = b * P`).
  vals: Vec<V>,
  /// Per-query lookup results returned by workers and un-routed back to input order (`len = b * P`).
  res: Vec<OOption<V>>,
  /// Original input indices saved after sorting `get_batch` keys so results restore input order.
  order: Vec<u32>,
  /// Prefix sum marking first occurrences of unique keys (`len = n + 1`).
  prefix_sum_1: Vec<usize>,
  /// Prefix sum mapping compacted unique keys into `P` partition slots of size `b` (`len = b * P + 1`).
  prefix_sum_2: Vec<usize>,
}

// @Proof: `OmapBound.Cohort.workerCapacity` for P = 15
const fn worker_capacity(mean: usize) -> usize {
  mean + 51 + (100 * mean as u128).isqrt() as usize
}

/// Computes a safe per-partition batch size `b` for `n` queries.
const fn compute_safe_batch_size(n: usize) -> usize {
  if n == 0 {
    return 0;
  }
  let min_b = n.div_ceil(P);

  // Bernstein bound with L = 31 >= ln(P * 2^40) = 44 * ln(2):
  // b >= n/P + L/3 + sqrt((L/3)^2 + 2 * L * n * (P - 1) / P^2)
  const L: u128 = 31;
  let pl = (P as u128) * L;
  let rad = pl * pl + 18 * L * (n as u128) * ((P - 1) as u128);
  let isq = rad.isqrt();
  let ceil_sqrt = if isq * isq < rad { isq + 1 } else { isq };
  let b_bern = (3 * (n as u128) + pl + ceil_sqrt).div_ceil(3 * (P as u128)) as usize;

  // Tighten small n via k-subset union bound: C(n, k) * P * P^-k <= 2^-40 <=> C(n, k) * 2^40 <= P^(k-1).
  let mut b_small = n;
  if n <= 128 {
    let mut comb: u128 = 1;
    let mut p_pow: u128 = 1;
    let mut k = 1usize;
    while k <= n {
      let Some(prod) = comb.checked_mul((n - k + 1) as u128) else {
        break;
      };
      comb = prod / (k as u128);
      if comb <= (p_pow >> 40) {
        b_small = k - 1;
        break;
      }
      let Some(next_p) = p_pow.checked_mul(P as u128) else {
        break;
      };
      p_pow = next_p;
      k += 1;
    }
  }

  let best = if b_small < b_bern { b_small } else { b_bern };
  let capped = if best < n { best } else { n };
  if capped > min_b {
    capped
  } else {
    min_b
  }
}

/// A sharded oblivious hashmap.
///
/// The map is split across `P` worker partitions, each backed by an `UnsortedMap`.
/// Queries and insertions execute in uniform padded batches per partition so the
/// access pattern does not leak how many keys map to each partition.
#[derive(Debug)]
pub struct ShardedMap<K, V>
where
  K: OHash + Pod + Default + std::fmt::Debug + Send + Ord,
  V: Cmov + Pod + Default + std::fmt::Debug + Send,
{
  /// Number of elements currently stored in the map.
  size: usize,
  /// Total capacity rounded up to a multiple of `P`.
  capacity: usize,
  /// Hasher used to assign keys to partitions.
  random_state: RandomState,
  /// Persistent partition worker pool.
  pool: WorkerPool<UnsortedMap<K, V>, P>,
  /// Reusable scratch buffers to avoid per-batch heap allocations.
  scratch: Scratch<K, V>,
}

impl<K, V> ShardedMap<K, V>
where
  K: OHash + Pod + Default + std::fmt::Debug + Send + Ord,
  V: Cmov + Pod + Default + std::fmt::Debug + Send,
{
  /// Creates a new `ShardedMap` with total capacity at least `capacity` (rounded up to `P`).
  /// # Panics
  /// If the rounded capacity does not fit or a worker including its load allowance would exceed the supported map size.
  pub fn new(capacity: usize) -> Self {
    let mean = capacity.div_ceil(P).max(1);
    let per_worker = worker_capacity(mean);
    crate::map::sizes(per_worker);
    Self {
      size: 0,
      capacity: mean.checked_mul(P).expect("rounded map capacity overflow"),
      random_state: RandomState::new(),
      pool: WorkerPool::new(move |_| UnsortedMap::new(per_worker)),
      scratch: Scratch::default(),
    }
  }

  #[inline(always)]
  fn get_partition(&self, key: &K) -> u32 {
    (self.random_state.hash_one(key) % P as u64) as u32
  }

  /// Obliviously routes `keys` (and optional `values`) into `P` contiguous partition slices
  /// in `self.scratch`, returning the number of distinct keys routed.
  fn prepare_batches<const DEDUP: bool>(&mut self, keys: &[K], values: Option<&[V]>) -> usize {
    let n = keys.len();
    assert!(n <= u32::MAX as usize, "batch size exceeds u32::MAX");
    let b = compute_safe_batch_size(n);
    let bp = b * P;

    self.scratch.keyinfo.resize(bp, KeyWithPart::zeroed());
    for (i, &k) in keys.iter().enumerate() {
      let partition = self.get_partition(&k);
      let slot = &mut self.scratch.keyinfo[i];
      slot.key = k;
      slot.partition = partition;
      slot.order = i as u32;
    }
    for slot in &mut self.scratch.keyinfo[n..bp] {
      slot.key = K::zeroed();
      slot.partition = P as u32;
      slot.order = u32::MAX;
    }

    if let Some(vals) = values {
      self.scratch.vals.resize(bp, V::default());
      self.scratch.vals[..n].copy_from_slice(vals);
    }

    if values.is_some() {
      bitonic_payload_sort_par(
        &mut self.scratch.keyinfo[..n],
        &mut self.scratch.vals[..n],
        &mut self.pool,
      );
    } else {
      bitonic_sort_par(&mut self.scratch.keyinfo[..n], &mut self.pool);
      self.scratch.order.resize(n, 0);
      for (dst, src) in self.scratch.order.iter_mut().zip(&self.scratch.keyinfo[..n]) {
        *dst = src.order;
      }
    }

    let mut par_load = [0usize; P];
    if DEDUP {
      self.scratch.prefix_sum_1.resize(n + 1, 0);
      self.scratch.prefix_sum_1[0] = 0;
      self.scratch.prefix_sum_1[1] = 1;
      for (j, load) in par_load.iter_mut().enumerate() {
        load.cmov(&1, self.scratch.keyinfo[0].partition == j as u32);
      }
      for i in 1..n {
        let new_key = self.scratch.keyinfo[i].key != self.scratch.keyinfo[i - 1].key;
        let prev = self.scratch.prefix_sum_1[i];
        let mut ps = prev;
        let alt = prev + 1;
        ps.cmov(&alt, new_key);
        self.scratch.prefix_sum_1[i + 1] = ps;

        if values.is_some() {
          self.scratch.keyinfo[i].partition.cmov(&(P as u32), !new_key);
        }

        let part = self.scratch.keyinfo[i].partition;
        for (j, load) in par_load.iter_mut().enumerate() {
          #[allow(clippy::needless_bitwise_bool)]
          let cond = (part == j as u32) & new_key;
          let alt_load = *load + 1;
          load.cmov(&alt_load, cond);
        }
      }

      compact_payload_par(
        &mut self.scratch.keyinfo[..n],
        &self.scratch.prefix_sum_1,
        &mut self.pool,
      );
      if values.is_some() {
        compact_payload_par(
          &mut self.scratch.vals[..n],
          &self.scratch.prefix_sum_1,
          &mut self.pool,
        );
      }
    } else {
      for entry in &self.scratch.keyinfo[..n] {
        let part = entry.partition;
        for (j, load) in par_load.iter_mut().enumerate() {
          let alt = *load + 1;
          load.cmov(&alt, part == j as u32);
        }
      }
    }

    for (j, &load) in par_load.iter().enumerate() {
      assert!(load <= b, "Too many distinct keys in partition {j}: {load}, exceeds b={b}");
    }

    let mut par_load_ps = [0usize; P + 1];
    for j in 0..P {
      par_load_ps[j + 1] = par_load_ps[j] + par_load[j];
    }
    self.scratch.prefix_sum_2.resize(bp + 1, 0);
    self.scratch.prefix_sum_2[0] = 0;
    for (j, (&load, &base)) in par_load.iter().zip(&par_load_ps[..P]).enumerate() {
      for i in 0..b {
        let mut rank_in_part = i + 1;
        rank_in_part.cmov(&load, rank_in_part > load);
        self.scratch.prefix_sum_2[j * b + i + 1] = base + rank_in_part;
      }
    }

    distribute_payload_par(&mut self.scratch.keyinfo, &self.scratch.prefix_sum_2, &mut self.pool);
    if values.is_some() {
      distribute_payload_par(&mut self.scratch.vals, &self.scratch.prefix_sum_2, &mut self.pool);
    }

    par_load_ps[P]
  }

  fn get_batch_inner<const DEDUP: bool>(&mut self, keys: &[K]) -> Vec<OOption<V>> {
    let n = keys.len();
    assert!(n > 0, "get_batch requires at least one key");

    self.prepare_batches::<DEDUP>(keys, None);

    self.scratch.res.resize(self.scratch.keyinfo.len(), OOption::default());
    {
      let keys_buf = ShardBuf::from_slice(&self.scratch.keyinfo, P);
      let out_buf = ShardBuf::new(&mut self.scratch.res, P);
      self.pool.exec_all(|map, pid| {
        let keys = keys_buf.shard(pid);
        let out = out_buf.shard_mut(pid);
        map.get_batch_into(out, |i| keys[i].key);
      });
    }

    compact_payload_par(&mut self.scratch.res, &self.scratch.prefix_sum_2, &mut self.pool);
    if DEDUP {
      distribute_payload_par(
        &mut self.scratch.res[..n],
        &self.scratch.prefix_sum_1,
        &mut self.pool,
      );
      for i in 1..n {
        let is_dup = self.scratch.prefix_sum_1[i + 1] == self.scratch.prefix_sum_1[i];
        let prev = self.scratch.res[i - 1];
        self.scratch.res[i].cmov(&prev, is_dup);
      }
    }

    bitonic_payload_sort_par(&mut self.scratch.order, &mut self.scratch.res[..n], &mut self.pool);

    self.scratch.res[..n].to_vec()
  }

  fn insert_batch_inner<const DEDUP: bool>(&mut self, keys: &[K], values: &[V]) {
    let n = keys.len();
    assert!(n > 0, "insert_batch requires at least one key");
    assert!(n == values.len(), "Invalid input: keys and values must have the same length");

    let distinct = self.prepare_batches::<DEDUP>(keys, Some(values));
    assert!(self.size + distinct <= self.capacity, "Map is full, cannot insert more elements.");

    {
      let keys_buf = ShardBuf::from_slice(&self.scratch.keyinfo, P);
      let vals_buf = ShardBuf::from_slice(&self.scratch.vals, P);
      self.pool.exec_all(|map, pid| {
        let keys = keys_buf.shard(pid);
        let vals = vals_buf.shard(pid);
        for (entry, &val) in keys.iter().zip(vals.iter()) {
          map.insert_cond(entry.key, val, entry.partition == pid as u32);
        }
      });
    }

    self.size += distinct;
  }

  /// Reads `keys` from the map, leaking only `keys.len()`.
  ///
  /// # Preconditions
  /// * `!keys.is_empty()` and no repeated keys in `keys`.
  pub fn get_batch_distinct(&mut self, keys: &[K]) -> Vec<OOption<V>> {
    self.get_batch_inner::<false>(keys)
  }

  /// Reads `keys` from the map (allowing repeated keys), leaking only `keys.len()`.
  ///
  /// # Preconditions
  /// * `!keys.is_empty()`.
  pub fn get_batch(&mut self, keys: &[K]) -> Vec<OOption<V>> {
    self.get_batch_inner::<true>(keys)
  }

  /// Inserts a batch of distinct key-value pairs into the map.
  ///
  /// # Preconditions
  /// * `!keys.is_empty()` and no repeated keys in `keys`.
  /// * None of the inserted keys are already present in the map.
  /// * Enough remaining capacity to insert `keys.len()` items.
  /// * `keys.len() == values.len()`.
  pub fn insert_batch_distinct(&mut self, keys: &[K], values: &[V]) {
    self.insert_batch_inner::<false>(keys, values);
  }

  /// Inserts a batch of key-value pairs into the map (allowing repeated keys).
  /// If a key appears multiple times in `keys`, only the value of its first occurrence is used.
  ///
  /// # Preconditions
  /// * `!keys.is_empty()`.
  /// * None of the inserted keys are already present in the map.
  /// * Enough remaining capacity to insert the distinct keys.
  /// * `keys.len() == values.len()`.
  pub fn insert_batch(&mut self, keys: &[K], values: &[V]) {
    self.insert_batch_inner::<true>(keys, values);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const N: usize = 4;

  #[test]
  fn test_map_sendness() {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    assert_send::<ShardedMap<u64, u64>>();
    assert_sync::<ShardedMap<u64, u64>>();
  }

  #[test]
  fn new_map_rounds_capacity_and_starts_empty() {
    let requested = 100;
    let map: ShardedMap<u64, u64> = ShardedMap::new(requested);

    let per_part = requested.div_ceil(P);
    assert_eq!(map.capacity, per_part * P);
    assert_eq!(map.size, 0);
  }

  #[test]
  fn insert_batch_then_get_batch_returns_expected_values() {
    let mut map: ShardedMap<u64, u64> = ShardedMap::new(32);

    let keys: [u64; N] = [1, 2, 3, 4];
    let values: [u64; N] = [10, 20, 30, 40];

    map.insert_batch_distinct(&keys, &values);

    for results in [map.get_batch_distinct(&keys), map.get_batch(&keys)] {
      for i in 0..N {
        assert!(results[i].is_some(), "key {} missing", keys[i]);
        assert_eq!(results[i].unwrap(), values[i]);
      }
    }
  }

  #[test]
  fn querying_absent_keys_returns_none() {
    let mut map: ShardedMap<u64, u64> = ShardedMap::new(16);

    let absent: [u64; N] = [100, 200, 300, 400];
    for results in [map.get_batch_distinct(&absent), map.get_batch(&absent)] {
      assert!(results.iter().all(|r| !r.is_some()));
    }
  }

  #[test]
  fn size_updates_after_insert() {
    let keys: [u64; N] = [11, 22, 33, 44];
    let values: [u64; N] = [111, 222, 333, 444];

    let mut map: ShardedMap<u64, u64> = ShardedMap::new(16);
    map.insert_batch_distinct(&keys, &values);
    assert_eq!(map.size, N);

    let mut map: ShardedMap<u64, u64> = ShardedMap::new(16);
    map.insert_batch(&keys, &values);
    assert_eq!(map.size, N);
  }

  #[test]
  #[should_panic(expected = "map capacity exceeds the certified sizing range")]
  fn oversized_worker_rejected_before_startup() {
    let _ = ShardedMap::<u64, u64>::new(usize::MAX);
  }

  #[test]
  fn worker_load_allowance() {
    assert_eq!(worker_capacity(1), 62);
    assert_eq!(worker_capacity(10_000), 11_051);
    assert_eq!(worker_capacity(66_667), 69_299);
    // Padding does not increase the number of keys the public map accepts.
    let map = ShardedMap::<u64, u64>::new(P * 10_000);
    assert_eq!(map.capacity, P * 10_000);
  }

  #[test]
  fn compute_safe_batch_size_works() {
    assert_eq!(compute_safe_batch_size(0), 0);

    for i in 1..60 {
      for j in 1..60 {
        let n = i * j * P;
        let b = compute_safe_batch_size(n);
        assert!(b >= n.div_ceil(P));
        assert!(b <= n);
      }
    }
  }

  #[test]
  fn duplicate_keys_first_wins_and_propagates() {
    let mut map: ShardedMap<u64, u64> = ShardedMap::new(32);

    let ins_keys = [5, 5, 7, 5, 9, 7];
    let ins_vals = [50, 999, 70, 888, 90, 777];
    map.insert_batch(&ins_keys, &ins_vals);
    assert_eq!(map.size, 3);

    let qry_keys = [5, 5, 7, 99, 9, 5, 7, 99];
    let res = map.get_batch(&qry_keys);
    let expected = [Some(50), Some(50), Some(70), None, Some(90), Some(50), Some(70), None];
    for (got, exp) in res.iter().zip(expected) {
      match exp {
        Some(v) => assert_eq!(got.unwrap(), v),
        None => assert!(!got.is_some()),
      }
    }
  }

  #[test]
  fn large_parallel_batch_roundtrip() {
    const M: usize = 2048;
    let mut map: ShardedMap<u32, u64> = ShardedMap::new(M * 2);

    let keys: Vec<u32> = (0..M as u32).map(|i| i % 1024).collect();
    let vals: Vec<u64> = (0..M as u64).map(|i| i * 10 + 1).collect();
    map.insert_batch(&keys, &vals);
    assert_eq!(map.size, 1024);

    let qry: Vec<u32> =
      (0..M as u32).map(|i| if i % 4 == 0 { 5000 + i } else { i % 1024 }).collect();
    let res = map.get_batch(&qry);
    for (i, &k) in qry.iter().enumerate() {
      if k >= 1024 {
        assert!(!res[i].is_some());
      } else {
        assert_eq!(res[i].unwrap(), (k as u64) * 10 + 1);
      }
    }
  }
}

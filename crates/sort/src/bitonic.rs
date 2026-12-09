//! Bitonic Sorter

use crate::utils::par_depth;
use assume::assume;
use rostl_primitives::{
  sharded_utils::{ParRunner, ShardBuf},
  traits::{cswap, Cmov, CswapIndex},
  utils::get_strictly_bigger_power_of_two,
};

#[inline(always)]
fn bitonic_merge_pow2<T, const UP: bool>(arr: &mut [T])
where
  T: Ord + Cmov + Copy,
{
  let n = arr.len();
  assume!(unsafe: n > 1 && n.is_power_of_two());

  let l2 = n.trailing_zeros();
  for sz in 0..l2 {
    let blocks = 1usize << sz;
    let s2 = n >> (sz + 1);
    for j in 0..blocks {
      let base = 2 * j * s2;
      for i in 0..s2 {
        let left = base + i;
        let right = left + s2;
        assume!(unsafe: right < arr.len());
        let cond = arr[left] <= arr[right];
        arr.cswap(left, right, if UP { !cond } else { cond });
      }
    }
  }
}

fn bitonic_merge<T, const UP: bool>(arr: &mut [T])
where
  T: Ord + Cmov + Copy,
{
  let size = arr.len();
  assume!(unsafe: size > 1);
  if size == 2 {
    let cond = arr[0] <= arr[1];
    arr.cswap(0, 1, if UP { !cond } else { cond });
    return;
  }

  let s2 = get_strictly_bigger_power_of_two(size - 1) >> 1;
  let (lo, hi) = arr.split_at_mut(s2);
  for (l, r) in lo[..hi.len()].iter_mut().zip(hi.iter_mut()) {
    let cond = *l <= *r;
    cswap(l, r, if UP { !cond } else { cond });
  }

  if s2 > 1 {
    bitonic_merge_pow2::<T, UP>(lo);
  }
  if hi.len() > 1 {
    bitonic_merge::<T, UP>(hi);
  }
}

fn bitonic_sort_inner<T, const UP: bool>(arr: &mut [T])
where
  T: Ord + Cmov + Copy,
{
  let size = arr.len();
  assume!(unsafe: size > 1);
  if size == 2 {
    let cond = arr[0] <= arr[1];
    arr.cswap(0, 1, if UP { !cond } else { cond });
    return;
  }

  let half = size >> 1;
  let (lo, hi) = arr.split_at_mut(half);
  if UP {
    bitonic_sort_inner::<T, true>(hi);
    if half > 1 {
      bitonic_sort_inner::<T, false>(lo);
    }
  } else {
    bitonic_sort_inner::<T, false>(hi);
    if half > 1 {
      bitonic_sort_inner::<T, true>(lo);
    }
  }
  bitonic_merge::<T, UP>(arr);
}

/// Sorts the given slice using the bitonic sort algorithm.
/// # Arguments
/// * `arr` - A mutable slice to be sorted.
/// # Oblivious
/// * Data-independent memory access pattern.
/// * Leaks: `arr.len()`
/// # Type Parameters
/// * `T` - The type of the elements in the slice. Must implement `Ord`, `Cmov`, and `Copy`.
pub fn bitonic_sort<T>(arr: &mut [T])
where
  T: Ord + Cmov + Copy,
{
  if arr.len() <= 1 {
    return;
  }
  bitonic_sort_inner::<T, true>(arr);
}

#[inline(always)]
fn bitonic_payload_merge_pow2<T, P, const UP: bool>(arr: &mut [T], payload: &mut [P])
where
  T: Ord + Cmov + Copy,
  P: Cmov + Copy,
{
  let n = arr.len();
  assume!(unsafe: n > 1 && n.is_power_of_two() && payload.len() == n);

  let l2 = n.trailing_zeros();
  for sz in 0..l2 {
    let blocks = 1usize << sz;
    let s2 = n >> (sz + 1);
    for j in 0..blocks {
      let base = 2 * j * s2;
      for i in 0..s2 {
        let left = base + i;
        let right = left + s2;
        assume!(unsafe: right < arr.len() && right < payload.len());
        let cond = arr[left] <= arr[right];
        let sw = if UP { !cond } else { cond };
        arr.cswap(left, right, sw);
        payload.cswap(left, right, sw);
      }
    }
  }
}

fn bitonic_payload_merge<T, P, const UP: bool>(arr: &mut [T], payload: &mut [P])
where
  T: Ord + Cmov + Copy,
  P: Cmov + Copy,
{
  let size = arr.len();
  assume!(unsafe: size > 1 && payload.len() == size);
  if size == 2 {
    let cond = arr[0] <= arr[1];
    let sw = if UP { !cond } else { cond };
    arr.cswap(0, 1, sw);
    payload.cswap(0, 1, sw);
    return;
  }

  let s2 = get_strictly_bigger_power_of_two(size - 1) >> 1;
  let (lo, hi) = arr.split_at_mut(s2);
  let (plo, phi) = payload.split_at_mut(s2);
  for ((l, r), (pl, pr)) in lo[..hi.len()]
    .iter_mut()
    .zip(hi.iter_mut())
    .zip(plo[..phi.len()].iter_mut().zip(phi.iter_mut()))
  {
    let cond = *l <= *r;
    let sw = if UP { !cond } else { cond };
    cswap(l, r, sw);
    cswap(pl, pr, sw);
  }

  if s2 > 1 {
    bitonic_payload_merge_pow2::<T, P, UP>(lo, plo);
  }
  if hi.len() > 1 {
    bitonic_payload_merge::<T, P, UP>(hi, phi);
  }
}

fn bitonic_payload_sort_inner<T, P, const UP: bool>(arr: &mut [T], payload: &mut [P])
where
  T: Ord + Cmov + Copy,
  P: Cmov + Copy,
{
  let size = arr.len();
  assume!(unsafe: size > 1 && payload.len() == size);
  if size == 2 {
    let cond = arr[0] <= arr[1];
    let sw = if UP { !cond } else { cond };
    arr.cswap(0, 1, sw);
    payload.cswap(0, 1, sw);
    return;
  }

  let half = size >> 1;
  let (lo, hi) = arr.split_at_mut(half);
  let (plo, phi) = payload.split_at_mut(half);
  if UP {
    bitonic_payload_sort_inner::<T, P, true>(hi, phi);
    if half > 1 {
      bitonic_payload_sort_inner::<T, P, false>(lo, plo);
    }
  } else {
    bitonic_payload_sort_inner::<T, P, false>(hi, phi);
    if half > 1 {
      bitonic_payload_sort_inner::<T, P, true>(lo, plo);
    }
  }
  bitonic_payload_merge::<T, P, UP>(arr, payload);
}

/// Sorts `arr` alongside `payload` using the bitonic sort algorithm.
/// # Arguments
/// * `arr` - A mutable slice to be sorted.
/// * `payload` - A mutable payload slice rearranged alongside `arr`.
/// # Requires
/// * `arr.len() == payload.len()`
/// # Oblivious
/// * Data-independent memory access pattern.
/// * Leaks: `arr.len()`
/// # Type Parameters
/// * `T` - The type of the elements in `arr`. Must implement `Ord`, `Cmov`, and `Copy`.
/// * `P` - The type of the elements in `payload`. Must implement `Cmov` and `Copy`.
pub fn bitonic_payload_sort<T, P>(arr: &mut [T], payload: &mut [P])
where
  T: Ord + Cmov + Copy,
  P: Cmov + Copy,
{
  if arr.len() <= 1 {
    return;
  }
  assert!(arr.len() == payload.len());
  bitonic_payload_sort_inner::<T, P, true>(arr, payload);
}

#[inline]
const fn bitonic_leaf_ascending(depth: usize, task_id: usize) -> bool {
  ((depth ^ task_id.count_ones() as usize) & 1) == 0
}

/// Sorts the given slice in parallel at the top recursion levels using `runner`.
/// Falls back to sequential `bitonic_sort` when `arr.len()` is small or `runner.max_threads() <= 1`.
pub fn bitonic_sort_par<T, R>(arr: &mut [T], runner: &mut R)
where
  T: Ord + Cmov + Copy + Send,
  R: ParRunner,
{
  let depth = par_depth(arr.len(), runner.max_threads());
  if depth == 0 {
    bitonic_sort(arr);
    return;
  }

  let leaves = ShardBuf::from_binary_tree(arr, depth);
  runner.par_for(leaves.num_shards(), |i| {
    let slice = leaves.shard_mut(i);
    if slice.len() > 1 {
      if bitonic_leaf_ascending(depth, i) {
        bitonic_sort_inner::<T, true>(slice);
      } else {
        bitonic_sort_inner::<T, false>(slice);
      }
    }
  });

  for d in (1..depth).rev() {
    let nodes = ShardBuf::from_binary_tree(arr, d);
    runner.par_for(nodes.num_shards(), |i| {
      let slice = nodes.shard_mut(i);
      if slice.len() > 1 {
        if bitonic_leaf_ascending(d, i) {
          bitonic_merge::<T, true>(slice);
        } else {
          bitonic_merge::<T, false>(slice);
        }
      }
    });
  }
  bitonic_merge::<T, true>(arr);
}

/// Sorts `arr` alongside `payload` in parallel at the top recursion levels using `runner`.
/// Falls back to sequential `bitonic_payload_sort` when `arr.len()` is small or `runner.max_threads() <= 1`.
pub fn bitonic_payload_sort_par<T, P, R>(arr: &mut [T], payload: &mut [P], runner: &mut R)
where
  T: Ord + Cmov + Copy + Send,
  P: Cmov + Copy + Send,
  R: ParRunner,
{
  assert!(arr.len() == payload.len());
  let depth = par_depth(arr.len(), runner.max_threads());
  if depth == 0 {
    bitonic_payload_sort(arr, payload);
    return;
  }

  let arr_leaves = ShardBuf::from_binary_tree(arr, depth);
  let pay_leaves = ShardBuf::from_binary_tree(payload, depth);
  runner.par_for(arr_leaves.num_shards(), |i| {
    let slice = arr_leaves.shard_mut(i);
    let pay = pay_leaves.shard_mut(i);
    if slice.len() > 1 {
      if bitonic_leaf_ascending(depth, i) {
        bitonic_payload_sort_inner::<T, P, true>(slice, pay);
      } else {
        bitonic_payload_sort_inner::<T, P, false>(slice, pay);
      }
    }
  });

  for d in (1..depth).rev() {
    let arr_nodes = ShardBuf::from_binary_tree(arr, d);
    let pay_nodes = ShardBuf::from_binary_tree(payload, d);
    runner.par_for(arr_nodes.num_shards(), |i| {
      let slice = arr_nodes.shard_mut(i);
      let pay = pay_nodes.shard_mut(i);
      if slice.len() > 1 {
        if bitonic_leaf_ascending(d, i) {
          bitonic_payload_merge::<T, P, true>(slice, pay);
        } else {
          bitonic_payload_merge::<T, P, false>(slice, pay);
        }
      }
    });
  }
  bitonic_payload_merge::<T, P, true>(arr, payload);
}

#[cfg(test)]
mod tests {
  use super::*;
  use rand::Rng;

  #[test]
  fn test_bitonic_sort() {
    for sz in 0..42 {
      let mut arr: Vec<u32> = (0..sz as u32).collect();
      for i in 0..sz {
        let j = rand::rng().random_range(0..sz);
        arr.swap(i, j);
      }
      bitonic_sort(&mut arr);
      assert_eq!(arr.len(), sz);
      for (i, v) in arr.iter().enumerate() {
        assert_eq!(*v, i as u32);
      }
    }
  }

  #[test]
  fn test_bitonic_sort_large() {
    let mut arr: Vec<u32> = (0..1000).rev().collect();
    bitonic_sort(&mut arr);
    assert_eq!(arr.len(), 1000);
    for (i, v) in arr.iter().enumerate() {
      assert_eq!(*v, i as u32);
    }

    let sz = rand::rng().random_range(0..1000);
    let mut arr: Vec<u32> = (0..sz as u32).rev().collect();
    // random permutation:
    for i in 0..sz {
      let j = rand::rng().random_range(0..sz);
      arr.swap(i, j);
    }
    bitonic_sort(&mut arr);
    assert_eq!(arr.len(), sz);
    for (i, v) in arr.iter().enumerate() {
      assert_eq!(*v, i as u32);
    }
  }

  #[test]
  fn test_bitonic_payload_sort() {
    for sz in 0..42 {
      let mut arr: Vec<u32> = (0..sz as u32).collect();
      let mut payload: Vec<u32> = (1000..1000 + sz as u32).collect();

      for i in 0..sz {
        let j = rand::rng().random_range(0..sz);
        arr.swap(i, j);
        payload.swap(i, j);
      }

      bitonic_payload_sort(&mut arr, &mut payload);

      assert_eq!(arr.len(), sz);
      assert_eq!(payload.len(), sz);
      for (i, v) in arr.iter().enumerate() {
        assert_eq!(*v, i as u32);
        assert_eq!(payload[i], 1000 + i as u32);
      }
    }
  }

  #[test]
  fn test_bitonic_sort_par() {
    let mut runner = rostl_primitives::sharded_utils::ScopedParRunner(16);
    for sz in [3333usize, 5555] {
      let mut arr: Vec<u32> = (0..sz as u32).rev().collect();
      let mut payload: Vec<u32> = (1000..1000 + sz as u32).rev().collect();
      for i in 0..sz {
        let j = rand::rng().random_range(0..sz);
        arr.swap(i, j);
        payload.swap(i, j);
      }

      let mut par_only = arr.clone();
      bitonic_sort_par(&mut par_only, &mut runner);
      bitonic_payload_sort_par(&mut arr, &mut payload, &mut runner);

      for i in 0..sz {
        assert_eq!(par_only[i], i as u32);
        assert_eq!(arr[i], i as u32);
        assert_eq!(payload[i], 1000 + i as u32);
      }
    }
  }
}

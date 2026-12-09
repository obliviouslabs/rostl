//! Bitonic Sorter
#![allow(unused_macros)]

use rostl_primitives::indexable::Indexable;
use rostl_primitives::traits::{Cmov, CswapIndex};

use crate::utils::par_depth;
use assume::assume;
use rostl_primitives::{
  sharded_utils::{ParRunner, ShardBuf},
  utils::get_strictly_bigger_power_of_two,
};

macro_rules! __bitonic_merge_pow2_body
{
  (
    $arr:ident, $start:ident, $size:ident,
    $swap_function: ident
  ) => {{
    assume!(unsafe: $size > 1);
    assume!(unsafe: $start + $size <= $arr.len());
    assume!(unsafe: $size.is_power_of_two());

    let l2 = $size.trailing_zeros();
    for sz in 0..l2 {
      let blocks = 1 << sz;
      let s2 = $size >> (sz + 1);
      for j in 0..blocks {
        for i in 0..s2 {
          let left = $start + 2 * j * s2 + i;
          let right = left + s2;
          assume!(unsafe: left < $arr.len());
          assume!(unsafe: right < $arr.len());
          let cond = $arr[left] <= $arr[right];
          if UP {
            $swap_function!(left, right, !cond);
          } else {
            $swap_function!(left, right, cond);
          }
        }
      }
    }
  }};
}

macro_rules! __bitonic_merge_body
{
  (
    $arr:ident, $start:ident, $size:ident,
    $swap_function: ident,
    $merge_pow2_call: ident,
    $merge_call: ident
  ) => {{
    assume!(unsafe: $size > 1);
    assume!(unsafe: $start + $size <= $arr.len());

    let p2 = get_strictly_bigger_power_of_two($size - 1);
    let s2: usize = p2 / 2;

    for i in 0..($size - s2) {
      let left = $start + i;
      let right = left + s2;
      assume!(unsafe: left < $arr.len());
      assume!(unsafe: right < $arr.len());
      let cond = $arr[left] <= $arr[right];
      if UP {
        $swap_function!(left, right, !cond);
      } else {
        $swap_function!(left, right, cond);
      }
    }

    if s2 > 1 {
      merge_pow2_call!($start, s2);
    }

    if $size - s2 > 1 {
      merge_call!($start + s2, $size - s2);
    }
  }};
}

macro_rules! __bitonic_sort_inner_body
{
  (
    $arr:ident, $start:ident, $size:ident,
    $sort_inner_call: ident,
    $merge_call: ident
  ) => {{
    assume!(unsafe: $size > 1);
    assume!(unsafe: $start + $size <= $arr.len());

    let half_size = $size / 2;

    if $size - half_size > 1 {
      $sort_inner_call!($start + half_size, $size - half_size, UP, DOWN);
      if half_size > 1 {
        $sort_inner_call!($start, half_size, DOWN, UP);
      }
    }

    $merge_call!($start, $size);
  }};
}

#[rustfmt::skip]
macro_rules! bitonic_expressions {
  ($arr: ident) => {
    macro_rules! swap_function {
      ($left:ident, $right:ident, $cond:expr) => {
        assume!(unsafe: $left < $arr.len());
        assume!(unsafe: $right < $arr.len());
        $arr.cswap($left, $right, $cond);
      };
    }
    macro_rules! merge_pow2_call {
      ($start:expr, $size:expr) => {{
        bitonic_merge_pow2::<T, C, UP>($arr, $start, $size);
      }};
    }
    macro_rules! merge_call {
      ($start:expr, $size:expr) => {{
        bitonic_merge::<T, C, UP>($arr, $start, $size);
      }};
    }
    macro_rules! sort_inner_call {
      ($start:expr, $size:expr, $UP:ident, $DOWN:ident) => {{
        bitonic_sort_inner::<T, C, $UP, $DOWN>($arr, $start, $size);
      }};
    }
  };
}

fn bitonic_merge<T, C, const UP: bool>(arr: &mut C, start: usize, size: usize)
where
  T: Ord + Cmov + Copy,
  C: Indexable<T> + ?Sized,
{
  bitonic_expressions!(arr);
  __bitonic_merge_body!(arr, start, size, swap_function, merge_pow2_call, merge_call);
}

#[inline(always)]
fn bitonic_merge_pow2<T, C, const UP: bool>(arr: &mut C, start: usize, size: usize)
where
  T: Ord + Cmov + Copy,
  C: Indexable<T> + ?Sized,
{
  bitonic_expressions!(arr);
  __bitonic_merge_pow2_body!(arr, start, size, swap_function);
}

fn bitonic_sort_inner<T, C, const UP: bool, const DOWN: bool>(
  arr: &mut C,
  start: usize,
  size: usize,
) where
  T: Ord + Cmov + Copy,
  C: Indexable<T> + ?Sized,
{
  bitonic_expressions!(arr);
  __bitonic_sort_inner_body!(arr, start, size, sort_inner_call, merge_call);
}

/// Sorts the given array using the bitonic sort algorithm.
/// # Arguments
/// * `arr` - A mutable reference to the array to be sorted.
/// # Oblivious
/// * Data-independent memory access pattern.
/// * Leaks: `arr.len()`
/// # Type Parameters
/// * `T` - The type of the elements in the array. Must implement `Ord`, `Cmov`, and `Copy`.
/// * `C` - The type of the container. Must be `Indexable<T>`.
///
pub fn bitonic_sort<T, C>(arr: &mut C)
where
  T: Ord + Cmov + Copy,
  C: Indexable<T> + ?Sized,
{
  if arr.len() <= 1 {
    return;
  }
  bitonic_sort_inner::<T, C, true, false>(arr, 0, arr.len());
}

#[rustfmt::skip]
macro_rules! bitonic_payload_expressions {
  ($arr: ident, $payload: ident) => {
    macro_rules! swap_function {
      ($left:ident, $right:ident, $cond:expr) => {
        assume!(unsafe: $left < $arr.len());
        assume!(unsafe: $right < $arr.len());
        assume!(unsafe: $left < $payload.len());
        assume!(unsafe: $right < $payload.len());
        assume!(unsafe: $arr.len() == $payload.len());
        $arr.cswap($left, $right, $cond);
        $payload.cswap($left, $right, $cond);
      };
    }
    macro_rules! merge_pow2_call {
      ($start:expr, $size:expr) => {
        bitonic_payload_merge_pow2::<T, C, P, UP>($arr, $payload, $start, $size);
      };
    }
    macro_rules! merge_call {
      ($start:expr, $size:expr) => {
        bitonic_payload_merge::<T, C, P, UP>($arr, $payload, $start, $size);
      };
    }
    macro_rules! sort_inner_call {
      ($start:expr, $size:expr, $UP:ident, $DOWN:ident) => {
        bitonic_payload_sort_inner::<T, C, P, $UP, $DOWN>($arr, $payload, $start, $size);
      };
    }
  };
}

fn bitonic_payload_merge<T, C, P, const UP: bool>(
  arr: &mut C,
  payload: &mut [P],
  start: usize,
  size: usize,
) where
  T: Ord + Cmov + Copy,
  P: Cmov + Copy,
  C: Indexable<T> + ?Sized,
{
  bitonic_payload_expressions!(arr, payload);
  __bitonic_merge_body!(arr, start, size, swap_function, merge_pow2_call, merge_call);
}

#[inline(always)]
fn bitonic_payload_merge_pow2<T, C, P, const UP: bool>(
  arr: &mut C,
  payload: &mut [P],
  start: usize,
  size: usize,
) where
  T: Ord + Cmov + Copy,
  P: Cmov + Copy,
  C: Indexable<T> + ?Sized,
{
  bitonic_payload_expressions!(arr, payload);
  __bitonic_merge_pow2_body!(arr, start, size, swap_function);
}

fn bitonic_payload_sort_inner<T, C, P, const UP: bool, const DOWN: bool>(
  arr: &mut C,
  payload: &mut [P],
  start: usize,
  size: usize,
) where
  T: Ord + Cmov + Copy,
  P: Cmov + Copy,
  C: Indexable<T> + ?Sized,
{
  bitonic_payload_expressions!(arr, payload);
  __bitonic_sort_inner_body!(arr, start, size, sort_inner_call, merge_call);
}

/// Sorts the given array using the bitonic sort algorithm.
/// # Arguments
/// * `arr` - A mutable reference to the array to be sorted.
/// * `payload` - A mutable reference to the payload array to be rearranged alongside the main array.
/// # Requires
/// * `arr.len() == payload.len()`
/// # Oblivious
/// * Data-independent memory access pattern.
/// * Leaks: `arr.len()`
/// # Type Parameters
/// * `T` - The type of the elements in the array. Must implement `Ord`, `Cmov`, and `Copy`.
/// * `C` - The type of the container. Must be `Indexable<T>`.
/// * `P` - The type of the payload container. Must be `Indexable<T>`.
///
pub fn bitonic_payload_sort<T, C, P>(arr: &mut C, payload: &mut [P])
where
  T: Ord + Cmov + Copy,
  P: Cmov + Copy,
  C: Indexable<T> + ?Sized,
{
  if arr.len() <= 1 {
    return;
  }
  assert!(arr.len() == payload.len());
  assume!(unsafe: arr.len() == payload.len());
  bitonic_payload_sort_inner::<T, C, P, true, false>(arr, payload, 0, arr.len());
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
        bitonic_sort_inner::<T, [T], true, false>(slice, 0, slice.len());
      } else {
        bitonic_sort_inner::<T, [T], false, true>(slice, 0, slice.len());
      }
    }
  });

  for d in (1..depth).rev() {
    let nodes = ShardBuf::from_binary_tree(arr, d);
    runner.par_for(nodes.num_shards(), |i| {
      let slice = nodes.shard_mut(i);
      if slice.len() > 1 {
        if bitonic_leaf_ascending(d, i) {
          bitonic_merge::<T, [T], true>(slice, 0, slice.len());
        } else {
          bitonic_merge::<T, [T], false>(slice, 0, slice.len());
        }
      }
    });
  }
  bitonic_merge::<T, [T], true>(arr, 0, arr.len());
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
        bitonic_payload_sort_inner::<T, [T], P, true, false>(slice, pay, 0, slice.len());
      } else {
        bitonic_payload_sort_inner::<T, [T], P, false, true>(slice, pay, 0, slice.len());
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
          bitonic_payload_merge::<T, [T], P, true>(slice, pay, 0, slice.len());
        } else {
          bitonic_payload_merge::<T, [T], P, false>(slice, pay, 0, slice.len());
        }
      }
    });
  }
  bitonic_payload_merge::<T, [T], P, true>(arr, payload, 0, arr.len());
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

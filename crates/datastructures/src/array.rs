//! Implements a fixed-size array with a fixed-size element type.
//! The array is oblivious to the access pattern.
//!

use std::{array::from_fn, mem::ManuallyDrop};

use assume::assume;
use bytemuck::{Pod, Zeroable};
use rand::SeedableRng;
use rand_chacha::ChaCha12Rng;
use rostl_oram::{
  circuit_oram::CircuitORAM,
  linear_oram::{oblivious_read_index, oblivious_write_index},
  prelude::{sample_pos, DefaultKey, PositionType, DUMMY_POS},
  recursive_oram::RecursivePositionMap,
};
#[cfg(test)]
use rostl_primitives::impl_cmov_for_pod;
use rostl_primitives::{
  cmov_body, cxchg_body, impl_cmov_for_generic_pod,
  traits::{_Cmovbase, Cmov},
};

/// A fixed sized array defined at compile time.
/// The size of the array is public.
pub type Array<T, const N: usize> = FixedArray<T, N>;
/// An array whose size is determined at runtime.
/// The size of the array is public.
/// The array is oblivious to the access pattern.
pub type DynamicArray<T> = MultiWayArray<T, 1>;
/// A fixed sized array defined at runtime.
/// The size of the array is public.
pub type DArray<T> = DynamicArray<T>;

/// A fixed-size oblivious array, optimal for small sizes.
/// The size of the array is public.
#[repr(C)]
#[derive(Debug)]
pub struct ShortArray<T, const N: usize>
// where T: Cmov Default,
{
  /// The underlying data storage, which is public
  pub(crate) data: [T; N],
}

impl<T, const N: usize> ShortArray<T, N>
where
  T: Cmov + Pod + Default,
{
  /// Creates a new `ShortArray` with the given size `n`.
  pub fn new() -> Self {
    Self { data: [T::default(); N] }
  }

  /// Reads from the index
  pub fn read(&self, index: usize, out: &mut T) {
    oblivious_read_index(&self.data, index, out);
  }

  /// Writes to the index
  pub fn write(&mut self, index: usize, value: T) {
    oblivious_write_index(&mut self.data, index, value);
  }
}

impl<T, const N: usize> ShortArray<T, N> {
  /// Returns the fixed length of the array.
  pub const fn len(&self) -> usize {
    N
  }
}

impl<T, const N: usize> Default for ShortArray<T, N>
where
  T: Cmov + Pod + Default,
{
  fn default() -> Self {
    Self::new()
  }
}

/// Number of elements of `T` packed per ORAM block (`> 32 B` elements are stored unpadded as `T`).
const fn elems_per_chunk<T>() -> usize {
  let sz = core::mem::size_of::<T>();
  if sz == 0 || sz > 32 {
    1
  } else {
    64 / sz
  }
}

/// Fixed 64-byte leaf chunk packing multiple small elements (`size_of::<T>() <= 32`) per ORAM block.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub(crate) struct PackedChunk<T: Cmov + Pod>([u64; 8], core::marker::PhantomData<T>);

// Safety: `PackedChunk<T>` is `#[repr(C, align(8))]` over `[u64; 8]` plus zero-sized `PhantomData<T>`.
unsafe impl<T: Cmov + Pod> Zeroable for PackedChunk<T> {}
unsafe impl<T: Cmov + Pod> Pod for PackedChunk<T> {}
impl_cmov_for_generic_pod!(PackedChunk<T>; where T: Cmov + Pod);

impl<T: Cmov + Pod> PackedChunk<T> {
  #[inline(always)]
  fn as_slice(&self) -> &[T] {
    let used = elems_per_chunk::<T>() * core::mem::size_of::<T>();
    bytemuck::cast_slice(&bytemuck::bytes_of(&self.0)[..used])
  }

  #[inline(always)]
  fn as_slice_mut(&mut self) -> &mut [T] {
    let used = elems_per_chunk::<T>() * core::mem::size_of::<T>();
    bytemuck::cast_slice_mut(&mut bytemuck::bytes_of_mut(&mut self.0)[..used])
  }
}

impl<T: Cmov + Pod + Default> Default for PackedChunk<T> {
  #[inline]
  fn default() -> Self {
    let mut chunk = Self::zeroed();
    chunk.as_slice_mut().fill_with(T::default);
    chunk
  }
}

impl<T: Cmov + Pod + std::fmt::Debug> std::fmt::Debug for PackedChunk<T> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    self.as_slice().fmt(f)
  }
}

/// ORAM backing for `MultiWayArray`: unpadded `T` when `size_of::<T>() > 32`, or packed 64B chunks.
#[derive(Debug)]
pub(crate) enum OramData<T: Cmov + Pod> {
  Single(CircuitORAM<T>),
  Chunk64(CircuitORAM<PackedChunk<T>>),
}

impl<T: Cmov + Pod + Default + std::fmt::Debug> OramData<T> {
  fn new(oram_chunks: usize) -> Self {
    if elems_per_chunk::<T>() == 1 {
      Self::Single(CircuitORAM::new(oram_chunks))
    } else {
      Self::Chunk64(CircuitORAM::new(oram_chunks))
    }
  }

  #[inline(always)]
  fn read_elem(
    &mut self,
    old_pos: PositionType,
    new_pos: PositionType,
    key: DefaultKey,
    sub_idx: usize,
    out: &mut T,
  ) {
    let chunk_len = elems_per_chunk::<T>();
    match self {
      Self::Single(oram) => {
        assume!(unsafe: chunk_len == 1);
        *out = T::default();
        let _ = oram.read(old_pos, new_pos, key, out);
      }
      Self::Chunk64(oram) => {
        assume!(unsafe: chunk_len > 1);
        let mut chunk = PackedChunk::<T>::default();
        let _ = oram.read(old_pos, new_pos, key, &mut chunk);
        oblivious_read_index(chunk.as_slice(), sub_idx, out);
      }
    }
  }

  #[inline(always)]
  fn prefetch_leaf(&self, pos: PositionType) {
    match self {
      Self::Single(oram) => oram.prefetch_leaf(pos),
      Self::Chunk64(oram) => oram.prefetch_leaf(pos),
    }
  }
}

impl<T: Cmov + Pod> OramData<T> {
  #[inline(always)]
  const fn max_n(&self) -> usize {
    match self {
      Self::Single(oram) => oram.max_n,
      Self::Chunk64(oram) => oram.max_n,
    }
  }
}

/// A fixed-size oblivious array, optimal for large sizes.
/// The size of the array is public.
#[derive(Debug)]
pub struct LongArray<T, const N: usize>
where
  T: Cmov + Pod,
{
  /// Underlying dynamic array of fixed size `N`
  data: DynamicArray<T>,
}
impl<T, const N: usize> LongArray<T, N>
where
  T: Cmov + Pod + Default + std::fmt::Debug,
{
  /// Creates a new `LongArray` with the given size `n`.
  pub fn new() -> Self {
    Self { data: DynamicArray::new(N) }
  }

  /// Reads from the index
  #[inline]
  pub fn read(&mut self, index: usize, out: &mut T) {
    self.data.read(index, out);
  }

  /// Writes to the index
  #[inline]
  pub fn write(&mut self, index: usize, value: T) {
    self.data.write(index, value);
  }
}

impl<T: Cmov + Pod, const N: usize> LongArray<T, N> {
  /// Returns the fixed length of the array.
  pub const fn len(&self) -> usize {
    N
  }
}

impl<T: Cmov + Pod + Default + std::fmt::Debug, const N: usize> Default for LongArray<T, N> {
  fn default() -> Self {
    Self::new()
  }
}

// UNDONE(git-52): Optimize SHORT_ARRAY_THRESHOLD
const SHORT_ARRAY_THRESHOLD: usize = 128;

/// A fixed-size array that switches between `ShortArray` and `LongArray` based on the size.
/// The size of the array is public.
///
/// # Invariants
/// if `N <= SHORT_ARRAY_THRESHOLD`, then `ShortArray` is used, otherwise `LongArray` is used.
///
#[repr(C)]
pub union FixedArray<T, const N: usize>
where
  T: Cmov + Pod,
{
  /// Short variant, linear scan
  short: ManuallyDrop<ShortArray<T, N>>,
  /// Long variant, oram
  long: ManuallyDrop<LongArray<T, N>>,
}

impl<T, const N: usize> Drop for FixedArray<T, N>
where
  T: Cmov + Pod,
{
  fn drop(&mut self) {
    if N <= SHORT_ARRAY_THRESHOLD {
      unsafe {
        ManuallyDrop::drop(&mut self.short);
      }
    } else {
      unsafe {
        ManuallyDrop::drop(&mut self.long);
      }
    }
  }
}

impl<T, const N: usize> std::fmt::Debug for FixedArray<T, N>
where
  T: Cmov + Pod + std::fmt::Debug,
{
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    if N <= SHORT_ARRAY_THRESHOLD {
      let short_array: &ManuallyDrop<ShortArray<T, N>>;
      unsafe {
        short_array = &self.short;
      }
      short_array.fmt(f)
    } else {
      let long_array: &ManuallyDrop<LongArray<T, N>>;
      unsafe {
        long_array = &self.long;
      }
      long_array.fmt(f)
    }
  }
}

impl<T, const N: usize> FixedArray<T, N>
where
  T: Cmov + Pod + Default + std::fmt::Debug,
{
  /// Creates a new `LongArray` with the given size `n`.
  pub fn new() -> Self {
    if N <= SHORT_ARRAY_THRESHOLD {
      FixedArray { short: ManuallyDrop::new(ShortArray::new()) }
    } else {
      FixedArray { long: ManuallyDrop::new(LongArray::new()) }
    }
  }

  /// Reads from the index
  pub fn read(&mut self, index: usize, out: &mut T) {
    if N <= SHORT_ARRAY_THRESHOLD {
      // Do an unsafe cast to avoid borrowing issues
      let short_array: &mut ManuallyDrop<ShortArray<T, N>>;
      unsafe {
        short_array = &mut self.short;
      }
      short_array.read(index, out);
    } else {
      let long_array: &mut ManuallyDrop<LongArray<T, N>>;
      unsafe {
        long_array = &mut self.long;
      }
      long_array.read(index, out);
    }
  }

  /// Writes to the index
  pub fn write(&mut self, index: usize, value: T) {
    if N <= SHORT_ARRAY_THRESHOLD {
      // Do an unsafe cast to avoid borrowing issues
      let short_array: &mut ManuallyDrop<ShortArray<T, N>>;
      unsafe {
        short_array = &mut self.short;
      }
      short_array.write(index, value);
    } else {
      let long_array: &mut ManuallyDrop<LongArray<T, N>>;
      unsafe {
        long_array = &mut self.long;
      }
      long_array.write(index, value);
    }
  }
}

impl<T: Cmov + Pod, const N: usize> FixedArray<T, N> {
  /// Returns the fixed length of the array.
  pub const fn len(&self) -> usize {
    N
  }
}

impl<T: Cmov + Pod + Default + std::fmt::Debug, const N: usize> Default for FixedArray<T, N> {
  fn default() -> Self {
    Self::new()
  }
}

// impl<T: Cmov + Pod + Default + std::fmt::Debug, const N: usize> Drop for FixedArray<T, N> {
//   fn drop(&mut self) {
//     if N <= SHORT_ARRAY_THRESHOLD {
//       let short_array: &mut ShortArray<T, N>;
//       unsafe {
//         short_array = std::mem::transmute::<&mut Self, &mut ShortArray<T, N>>(self);
//       }
//       std::mem::drop(short_array);
//     } else {
//       let long_array: &mut LongArray<T, N>;
//       unsafe {
//         long_array = std::mem::transmute::<&mut Self, &mut LongArray<T, N>>(self);
//       }
//       std::mem::drop(long_array);
//     }
//   }
// }

/// A set of `W` subarrays that can be used to store a fixed number of total elements defined at `new` time. It is leaked which subarray is being accessed.
///
#[derive(Debug)]
pub struct MultiWayArray<T, const W: usize>
where
  T: Cmov + Pod,
{
  /// The actual data storage oram
  pub(crate) data: OramData<T>,
  /// The position maps for each subarray
  pub(crate) pos_map: [RecursivePositionMap; W],
  /// Logical length of each subarray
  n: usize,
  /// Inline PRNG to avoid thread-local RNG lookups on every access
  pub(crate) rng: ChaCha12Rng,
}

impl<T, const W: usize> MultiWayArray<T, W>
where
  T: Cmov + Pod + Default + std::fmt::Debug,
{
  /// Returns the length of each subarray.
  #[inline(always)]
  pub const fn len(&self) -> usize {
    self.n
  }

  /// Creates a new `MultiWayArray` with the given size `n` and up to `n` total non-empty elements.
  pub fn new(n: usize) -> Self {
    Self::new_with_max_elements(n, n)
  }

  /// Creates a new `MultiWayArray` where each of the `W` subarrays has length `n`
  /// and at most `max_elements` non-empty elements are stored across all subarrays combined.
  pub fn new_with_max_elements(n: usize, max_elements: usize) -> Self {
    assume!(unsafe: W.is_power_of_two());
    assume!(unsafe: n > 0);
    assume!(unsafe: max_elements > 0);
    let num_chunks = n.div_ceil(elems_per_chunk::<T>());
    let oram_chunks = max_elements.div_ceil(elems_per_chunk::<T>()).min(W * num_chunks);
    debug_assert!(W * num_chunks <= DefaultKey::MAX as usize);
    let data = OramData::new(oram_chunks);
    let leaf_max = data.max_n();
    Self {
      data,
      pos_map: from_fn(|_| RecursivePositionMap::new_with_leaf_max(num_chunks, leaf_max)),
      n,
      rng: ChaCha12Rng::from_os_rng(),
    }
  }

  #[inline(always)]
  fn step_pos(
    &mut self,
    subarray: usize,
    chunk_idx: usize,
  ) -> (PositionType, PositionType, DefaultKey) {
    debug_assert!(subarray < W, "Subarray index out of bounds");
    let new_pos = sample_pos(&mut self.rng, self.data.max_n());
    let old_pos = self.pos_map[subarray].access_position(chunk_idx, new_pos);
    let key = ((chunk_idx << W.ilog2()) | subarray) as DefaultKey;
    (old_pos, new_pos, key)
  }

  /// Resizes each subarray to have `n` elements.
  pub fn resize(&mut self, n: usize) {
    let copy_len = self.n.min(n);
    let mut new_array = Self::new(n);
    let chunk_len = elems_per_chunk::<T>();
    let num_copy_chunks = copy_len.div_ceil(chunk_len);
    let rem = copy_len % chunk_len;
    for w in 0..W {
      for chunk_idx in 0..num_copy_chunks {
        let (old_pos, new_pos, key) = self.step_pos(w, chunk_idx);
        let (dst_old, mut dst_new, dst_key) = new_array.step_pos(w, chunk_idx);
        let is_tail = rem > 0 && chunk_idx + 1 == num_copy_chunks;
        match (&mut self.data, &mut new_array.data) {
          (OramData::Single(src), OramData::Single(dst)) => {
            assume!(unsafe: chunk_len == 1);
            let mut elem = T::default();
            let found = src.read(old_pos, new_pos, key, &mut elem);
            dst_new.cmov(&DUMMY_POS, !found);
            dst.write_or_insert(dst_old, dst_new, dst_key, elem);
          }
          (OramData::Chunk64(src), OramData::Chunk64(dst)) => {
            assume!(unsafe: chunk_len > 1);
            let mut chunk = PackedChunk::<T>::default();
            let found = src.read(old_pos, new_pos, key, &mut chunk);
            if is_tail {
              chunk.as_slice_mut()[rem..].fill_with(T::default);
            }
            dst_new.cmov(&DUMMY_POS, !found);
            dst.write_or_insert(dst_old, dst_new, dst_key, chunk);
          }
          _ => unreachable!(),
        }
      }
    }
    // UNDONE(git-57): Is this 0 cost in rust? MultiWayArray is noncopy, so I would expect move semantics here, but double check
    *self = new_array;
  }

  /// Reads from the subarray and index
  pub fn read_subarray(&mut self, subarray: usize, index: usize, out: &mut T) {
    debug_assert!(index < self.n, "Index out of bounds");
    let chunk_len = elems_per_chunk::<T>();
    let (old_pos, new_pos, key) = self.step_pos(subarray, index / chunk_len);
    self.data.read_elem(old_pos, new_pos, key, index % chunk_len, out);
  }

  /// Reads one element from each of the `W` subarrays, prefetching all `W` tree paths upfront.
  pub fn read_all_subarrays(&mut self, indices: [usize; W], outs: &mut [T; W]) {
    let chunk_len = elems_per_chunk::<T>();
    let mut old_pos = [0 as PositionType; W];
    let mut new_pos = [0 as PositionType; W];
    let mut keys = [0 as DefaultKey; W];
    let mut sub_indices = [0usize; W];
    for (w, &idx) in indices.iter().enumerate() {
      assume!(unsafe: idx < self.n);
      (old_pos[w], new_pos[w], keys[w]) = self.step_pos(w, idx / chunk_len);
      sub_indices[w] = idx % chunk_len;
    }
    for &p in &old_pos {
      self.data.prefetch_leaf(p);
    }
    for w in 0..W {
      self.data.read_elem(old_pos[w], new_pos[w], keys[w], sub_indices[w], &mut outs[w]);
    }
  }

  /// Writes to the subarray and index
  pub fn write_subarray(&mut self, subarray: usize, index: usize, value: T) {
    debug_assert!(index < self.n, "Index out of bounds");
    let chunk_len = elems_per_chunk::<T>();
    let (old_pos, new_pos, key) = self.step_pos(subarray, index / chunk_len);
    match &mut self.data {
      OramData::Single(oram) => {
        assume!(unsafe: chunk_len == 1);
        oram.write_or_insert(old_pos, new_pos, key, value);
      }
      OramData::Chunk64(oram) => {
        assume!(unsafe: chunk_len > 1);
        let sub_idx = index % chunk_len;
        oram.update(old_pos, new_pos, key, |chunk| {
          oblivious_write_index(chunk.as_slice_mut(), sub_idx, value);
          (true, ())
        });
      }
    }
  }

  /// Updates the value at the subarray and index using `update_func`, which returns `(keep, output)`.
  /// If `keep` is false, the entry is dropped from the underlying ORAM.
  pub fn update_subarray<R, F>(
    &mut self,
    subarray: usize,
    index: usize,
    update_func: F,
  ) -> (bool, R)
  where
    F: FnOnce(&mut T) -> (bool, R),
  {
    debug_assert!(index < self.n, "Index out of bounds");
    let chunk_len = elems_per_chunk::<T>();
    let (old_pos, new_pos, key) = self.step_pos(subarray, index / chunk_len);
    match &mut self.data {
      OramData::Single(oram) => {
        assume!(unsafe: chunk_len == 1);
        oram.update(old_pos, new_pos, key, update_func)
      }
      OramData::Chunk64(oram) => {
        assume!(unsafe: chunk_len > 1);
        let sub_idx = index % chunk_len;
        oram.update(old_pos, new_pos, key, |chunk| {
          let mut elem = T::default();
          oblivious_read_index(chunk.as_slice(), sub_idx, &mut elem);
          let (keep, r) = update_func(&mut elem);
          elem.cmov(&T::default(), !keep);
          oblivious_write_index(chunk.as_slice_mut(), sub_idx, elem);
          (true, r)
        })
      }
    }
  }
}

impl<T> DynamicArray<T>
where
  T: Cmov + Pod + Default + std::fmt::Debug,
{
  /// Reads from the index
  #[inline]
  pub fn read(&mut self, index: usize, out: &mut T) {
    self.read_subarray(0, index, out);
  }

  /// Writes to the index
  #[inline]
  pub fn write(&mut self, index: usize, value: T) {
    self.write_subarray(0, index, value);
  }

  /// Updates the value at the index using `update_func`, which returns `(keep, output)`.
  /// If `keep` is false, the entry is dropped from the underlying ORAM.
  #[inline]
  pub fn update<R, F>(&mut self, index: usize, update_func: F) -> (bool, R)
  where
    F: FnOnce(&mut T) -> (bool, R),
  {
    self.update_subarray(0, index, update_func)
  }
}

// UNDONE(git-30): Benchmark short array
// UNDONE(git-30): Benchmark long array
// UNDONE(git-30): Benchmark fixed array
// UNDONE(git-30): Benchmark dynamic array
// If in rust update monorfization is truly 0-cost, ten we can implement the following two via an update function:
// UNDONE(git-31): Implement versions of read and write that hide the operation from the caller.
// UNDONE(git-31): Implement read and write that have an enable flag (maybe_read, maybe_write).

#[cfg(test)]
#[allow(clippy::reversed_empty_ranges)]
mod tests {
  use super::*;

  macro_rules! m_test_fixed_array_exhaustive {
    ($arraytp:ident, $valtp:ty, $size:expr) => {{
      println!("Testing {} with size {}", stringify!($arraytp), $size);
      let mut arr = $arraytp::<$valtp, $size>::new();
      assert_eq!(arr.len(), $size);
      for i in 0..$size {
        let mut value = Default::default();
        arr.read(i, &mut value);
        assert_eq!(value, Default::default());
      }
      assert_eq!(arr.len(), $size);
      for i in 0..$size {
        let value = i as $valtp;
        arr.write(i, value);
      }
      assert_eq!(arr.len(), $size);
      for i in 0..$size {
        let mut value = Default::default();
        arr.read(i, &mut value);
        let v = i as $valtp;
        assert_eq!(value, v);
      }
      assert_eq!(arr.len(), $size);
    }};
  }

  macro_rules! m_test_multiway_array_exhaustive {
    ($arraytp:ident, $valtp:ty, $size:expr, $ways:expr) => {{
      println!("Testing {} with size {}", stringify!($arraytp), $size);
      let mut arr = $arraytp::<$valtp, $ways>::new($size);
      assert_eq!(arr.len(), $size);
      for w in 0..$ways {
        for i in 0..$size {
          let mut value = Default::default();
          arr.read_subarray(w, i, &mut value);
          assert_eq!(value, Default::default());
        }
      }
      assert_eq!(arr.len(), $size);

      for w in 0..$ways {
        for i in 0..($size / $ways) {
          let value = (i + w) as $valtp;
          arr.write_subarray(w, i, value);
        }
      }
      assert_eq!(arr.len(), $size);
      for w in 0..$ways {
        for i in 0..($size / $ways) {
          let mut value = Default::default();
          arr.read_subarray(w, i, &mut value);
          let v = (i + w) as $valtp;
          assert_eq!(value, v);
        }
      }
      assert_eq!(arr.len(), $size);
    }};
  }

  macro_rules! m_test_dynamic_array_exhaustive {
    ($arraytp:ident, $valtp:ty, $size:expr) => {{
      println!("Testing {} with size {}", stringify!($arraytp), $size);
      let mut arr = $arraytp::<$valtp>::new($size);
      assert_eq!(arr.len(), $size);
      for i in 0..$size {
        let mut value = Default::default();
        arr.read(i, &mut value);
        assert_eq!(value, Default::default());
      }
      assert_eq!(arr.len(), $size);
      for i in 0..$size {
        let value = i as $valtp;
        arr.write(i, value);
      }
      assert_eq!(arr.len(), $size);
      for i in 0..$size {
        let mut value = Default::default();
        arr.read(i, &mut value);
        let v = i as $valtp;
        assert_eq!(value, v);
      }
      assert_eq!(arr.len(), $size);
      arr.resize($size + 1);
      assert_eq!(arr.len(), $size + 1);
      for i in 0..$size {
        let mut value = Default::default();
        arr.read(i, &mut value);
        let v = i as $valtp;
        assert_eq!(value, v);
      }
      assert_eq!(arr.len(), $size + 1);
      for i in $size..($size + 1) {
        let mut value = Default::default();
        arr.read(i, &mut value);
        assert_eq!(value, Default::default());
      }
      assert_eq!(arr.len(), $size + 1);
      arr.resize(2 * $size);
      assert_eq!(arr.len(), 2 * $size);
      for i in 0..$size {
        let mut value = Default::default();
        arr.read(i, &mut value);
        let v = i as $valtp;
        assert_eq!(value, v);
      }
      assert_eq!(arr.len(), 2 * $size);
      for i in $size..(2 * $size) {
        let mut value = Default::default();
        arr.read(i, &mut value);
        assert_eq!(value, Default::default());
      }
      assert_eq!(arr.len(), 2 * $size);
      // UNDONE(git-29): Test update
    }};
  }

  #[test]
  fn test_fixed_arrays() {
    m_test_fixed_array_exhaustive!(ShortArray, u32, 1);
    m_test_fixed_array_exhaustive!(ShortArray, u32, 2);
    m_test_fixed_array_exhaustive!(ShortArray, u32, 3);
    m_test_fixed_array_exhaustive!(ShortArray, u64, 15);
    m_test_fixed_array_exhaustive!(ShortArray, u8, 33);
    m_test_fixed_array_exhaustive!(ShortArray, u64, 200);

    m_test_fixed_array_exhaustive!(LongArray, u32, 1);
    m_test_fixed_array_exhaustive!(LongArray, u32, 2);
    m_test_fixed_array_exhaustive!(LongArray, u32, 3);
    m_test_fixed_array_exhaustive!(LongArray, u64, 15);
    m_test_fixed_array_exhaustive!(LongArray, u8, 33);

    m_test_fixed_array_exhaustive!(FixedArray, u32, 1);
    m_test_fixed_array_exhaustive!(FixedArray, u32, 2);
    m_test_fixed_array_exhaustive!(FixedArray, u32, 3);
    m_test_fixed_array_exhaustive!(FixedArray, u64, 15);
    m_test_fixed_array_exhaustive!(FixedArray, u8, 33);
    m_test_fixed_array_exhaustive!(FixedArray, u64, 200);
  }

  #[test]
  fn test_multiway_array() {
    m_test_multiway_array_exhaustive!(MultiWayArray, u32, 1, 1);
    m_test_multiway_array_exhaustive!(MultiWayArray, u32, 2, 1);
    m_test_multiway_array_exhaustive!(MultiWayArray, u32, 3, 1);
    m_test_multiway_array_exhaustive!(MultiWayArray, u64, 15, 1);
    m_test_multiway_array_exhaustive!(MultiWayArray, u8, 33, 1);
    m_test_multiway_array_exhaustive!(MultiWayArray, u64, 200, 1);

    m_test_multiway_array_exhaustive!(MultiWayArray, u32, 1, 2);
    m_test_multiway_array_exhaustive!(MultiWayArray, u32, 2, 2);
    m_test_multiway_array_exhaustive!(MultiWayArray, u32, 3, 2);
    m_test_multiway_array_exhaustive!(MultiWayArray, u64, 15, 2);
    m_test_multiway_array_exhaustive!(MultiWayArray, u8, 33, 2);
    m_test_multiway_array_exhaustive!(MultiWayArray, u64, 200, 2);

    m_test_multiway_array_exhaustive!(MultiWayArray, u32, 1, 4);
    m_test_multiway_array_exhaustive!(MultiWayArray, u32, 2, 4);
    m_test_multiway_array_exhaustive!(MultiWayArray, u32, 3, 4);
    m_test_multiway_array_exhaustive!(MultiWayArray, u64, 15, 4);
    m_test_multiway_array_exhaustive!(MultiWayArray, u8, 33, 4);
    m_test_multiway_array_exhaustive!(MultiWayArray, u64, 200, 4);

    // Multi-way resize across chunk boundaries (both grow and shrink)
    let mut mw = MultiWayArray::<u64, 2>::new(15);
    for i in 0..15 {
      mw.write_subarray(i & 1, i, (i as u64) * 10 + 1);
    }
    mw.resize(35);
    assert_eq!(mw.len(), 35);
    mw.resize(10);
    assert_eq!(mw.len(), 10);
    mw.resize(20);
    for w in 0..2 {
      for i in 0..20 {
        let mut out = 0;
        mw.read_subarray(w, i, &mut out);
        let expected = if i < 10 && (i & 1) == w { (i as u64) * 10 + 1 } else { 0 };
        assert_eq!(out, expected);
      }
    }
  }

  #[test]
  fn test_dynamic_array() {
    m_test_dynamic_array_exhaustive!(DynamicArray, u32, 1);
    m_test_dynamic_array_exhaustive!(DynamicArray, u32, 2);
    m_test_dynamic_array_exhaustive!(DynamicArray, u32, 3);
    m_test_dynamic_array_exhaustive!(DynamicArray, u64, 15);
    m_test_dynamic_array_exhaustive!(DynamicArray, u8, 33);
    m_test_dynamic_array_exhaustive!(DynamicArray, u64, 200);
  }

  #[test]
  fn test_dynamic_array_chunked_and_unchunked() {
    // Chunked64 (8xu64 per 64B chunk) across resize + update keep/drop
    let mut arr = DynamicArray::<u64>::new(200);
    for i in 0..200 {
      arr.write(i, (i as u64) * 10 + 1);
    }
    arr.resize(2200);
    for i in 0..200 {
      let mut out = 0;
      arr.read(i, &mut out);
      assert_eq!(out, (i as u64) * 10 + 1);
    }
    for i in [200, 207, 1500, 2199] {
      arr.write(i, i as u64 + 99);
    }
    let (_, old) = arr.update(207, |v| {
      let prev = *v;
      *v += 1;
      (true, prev)
    });
    assert_eq!(old, 306);
    let mut out = 0;
    arr.read(207, &mut out);
    assert_eq!(out, 307);
    arr.update(207, |_| (false, ()));
    arr.read(207, &mut out);
    assert_eq!(out, 0);
    arr.resize(2500);
    arr.read(2199, &mut out);
    assert_eq!(out, 2298);

    // Unchunked (>32B, 56B elements) + shrink/regrow
    #[repr(C)]
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Zeroable, Pod)]
    struct Elem56([u64; 7]);
    impl_cmov_for_pod!(Elem56);

    let mut big = DynamicArray::<Elem56>::new(400);
    big.write(17, Elem56([17; 7]));
    big.write(25, Elem56([25; 7]));
    big.update(17, |e| {
      e.0[3] = 99;
      (true, ())
    });
    big.resize(18);
    big.resize(30);
    let mut got = Elem56::default();
    big.read(17, &mut got);
    assert_eq!(got.0, [17, 17, 17, 99, 17, 17, 17]);
    big.read(25, &mut got);
    assert_eq!(got.0, [0; 7]);

    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Zeroable, Pod)]
    struct NonZeroDefault(u64);
    impl Default for NonZeroDefault {
      fn default() -> Self {
        Self(777)
      }
    }
    impl_cmov_for_pod!(NonZeroDefault);

    let mut nz = DynamicArray::<NonZeroDefault>::new(12);
    nz.write(2, NonZeroDefault(42));
    let mut nz_out = NonZeroDefault(0);
    nz.read(2, &mut nz_out);
    assert_eq!(nz_out, NonZeroDefault(42));
    nz.read(3, &mut nz_out);
    assert_eq!(nz_out, NonZeroDefault(777));
  }

  #[test]
  fn test_read_all_subarrays() {
    let mut chunked = MultiWayArray::<u64, 2>::new(64);
    chunked.write_subarray(0, 5, 111);
    chunked.write_subarray(1, 9, 222);
    let mut outs = [0u64; 2];
    chunked.read_all_subarrays([5, 9], &mut outs);
    assert_eq!(outs, [111, 222]);

    #[repr(C)]
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Zeroable, Pod)]
    struct Big([u64; 8]);
    impl_cmov_for_pod!(Big);
    let mut single = MultiWayArray::<Big, 2>::new(16);
    single.write_subarray(0, 1, Big([1; 8]));
    single.write_subarray(1, 3, Big([3; 8]));
    let mut bouts = [Big::default(); 2];
    single.read_all_subarrays([2, 3], &mut bouts);
    assert_eq!(bouts, [Big::default(), Big([3; 8])]);
  }
}

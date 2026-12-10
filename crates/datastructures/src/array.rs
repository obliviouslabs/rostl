//! Implements a fixed-size array with a fixed-size element type.
//! The array is oblivious to the access pattern.
//!

use std::{array::from_fn, mem::ManuallyDrop};

use assume::assume;
use bytemuck::{Pod, Zeroable};
use rand::{RngCore, SeedableRng};
use rand_chacha::ChaCha12Rng;
use rostl_oram::{
  circuit_oram::CircuitORAM,
  linear_oram::{oblivious_read_index, oblivious_write_index},
  prelude::{DefaultKey, PositionType, DUMMY_POS},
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

#[inline(always)]
fn sample_pos(rng: &mut ChaCha12Rng, max_n_pow2: usize) -> PositionType {
  assume!(unsafe: max_n_pow2 > 0);
  assume!(unsafe: max_n_pow2.is_power_of_two());
  (rng.next_u32() as PositionType) & ((max_n_pow2 - 1) as PositionType)
}

/// Packs multiple small elements (`size_of::<T>() <= 32`) into a 64-byte leaf chunk, or stores one `T`.
#[repr(C)]
#[derive(Clone, Copy)]
union LeafChunk<T: Cmov + Pod> {
  single: T,
  chunk64: [u64; 8],
}

// Safety: `T: Pod` and `[u64; 8]: Pod`, and every `LeafChunk` is zero-initialized via `Self::zeroed()`.
unsafe impl<T: Cmov + Pod> Zeroable for LeafChunk<T> {}
unsafe impl<T: Cmov + Pod> Pod for LeafChunk<T> {}
impl_cmov_for_generic_pod!(LeafChunk<T>; where T: Cmov + Pod);

impl<T: Cmov + Pod> LeafChunk<T> {
  const ELEMS: usize = {
    let sz = core::mem::size_of::<T>();
    if sz == 0 || sz > 32 {
      1
    } else {
      64 / sz
    }
  };

  #[inline(always)]
  fn from_single(val: T) -> Self {
    if core::mem::size_of::<T>() >= core::mem::size_of::<Self>() {
      Self { single: val }
    } else {
      let mut chunk = Self::zeroed();
      chunk.single = val;
      chunk
    }
  }

  #[inline(always)]
  fn as_slice(&self) -> &[T] {
    let used = Self::ELEMS * core::mem::size_of::<T>();
    bytemuck::cast_slice(&bytemuck::bytes_of(self)[..used])
  }

  #[inline(always)]
  fn as_slice_mut(&mut self) -> &mut [T] {
    let used = Self::ELEMS * core::mem::size_of::<T>();
    bytemuck::cast_slice_mut(&mut bytemuck::bytes_of_mut(self)[..used])
  }
}

impl<T: Cmov + Pod + Default> Default for LeafChunk<T> {
  #[inline]
  fn default() -> Self {
    if Self::ELEMS == 1 {
      Self::from_single(T::default())
    } else {
      let mut chunk = Self::zeroed();
      for slot in chunk.as_slice_mut() {
        *slot = T::default();
      }
      chunk
    }
  }
}

impl<T: Cmov + Pod + std::fmt::Debug> std::fmt::Debug for LeafChunk<T> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    if Self::ELEMS == 1 {
      // Safety: single-element chunks always store a valid initialized `single: T`.
      unsafe { self.single.fmt(f) }
    } else {
      self.as_slice().fmt(f)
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
  data: CircuitORAM<LeafChunk<T>>,
  /// The position maps for each subarray
  pos_map: [RecursivePositionMap; W],
  /// Logical length of each subarray
  n: usize,
  /// Inline PRNG to avoid thread-local RNG lookups on every access
  rng: ChaCha12Rng,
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
    let num_chunks = n.div_ceil(LeafChunk::<T>::ELEMS);
    let oram_chunks = max_elements.div_ceil(LeafChunk::<T>::ELEMS).min(W * num_chunks);
    debug_assert!(W * num_chunks <= DefaultKey::MAX as usize);
    let data = CircuitORAM::new(oram_chunks);
    let leaf_max = data.max_n;
    Self {
      data,
      pos_map: from_fn(|_| RecursivePositionMap::new_with_leaf_max(num_chunks, leaf_max)),
      n,
      rng: ChaCha12Rng::from_os_rng(),
    }
  }

  #[inline(always)]
  fn get_real_index(subarray: usize, chunk_idx: usize) -> DefaultKey {
    debug_assert!(subarray < W, "Subarray index out of bounds");
    ((chunk_idx << W.ilog2()) | subarray) as DefaultKey
  }

  #[inline]
  fn read_chunk(&mut self, subarray: usize, chunk_idx: usize, chunk: &mut LeafChunk<T>) -> bool {
    let new_pos = sample_pos(&mut self.rng, self.data.max_n);
    let old_pos = self.pos_map[subarray].access_position(chunk_idx, new_pos);
    let real_index = Self::get_real_index(subarray, chunk_idx);
    self.data.read(old_pos, new_pos, real_index, chunk)
  }

  #[inline]
  fn write_chunk(&mut self, subarray: usize, chunk_idx: usize, chunk: LeafChunk<T>, keep: bool) {
    let new_pos = sample_pos(&mut self.rng, self.data.max_n);
    let old_pos = self.pos_map[subarray].access_position(chunk_idx, new_pos);
    let real_index = Self::get_real_index(subarray, chunk_idx);
    let mut target_pos = DUMMY_POS;
    target_pos.cmov(&new_pos, keep);
    self.data.write_or_insert(old_pos, target_pos, real_index, chunk);
  }

  /// Resizes each subarray to have `n` elements.
  pub fn resize(&mut self, n: usize) {
    let copy_len = self.n.min(n);
    let mut new_array = Self::new(n);
    let chunk_len = LeafChunk::<T>::ELEMS;
    let full_chunks = copy_len / chunk_len;
    let rem = copy_len % chunk_len;
    for w in 0..W {
      for chunk_idx in 0..full_chunks {
        let mut chunk = LeafChunk::<T>::default();
        let found = self.read_chunk(w, chunk_idx, &mut chunk);
        new_array.write_chunk(w, chunk_idx, chunk, found);
      }
      if chunk_len > 1 && rem > 0 {
        let mut chunk = LeafChunk::<T>::default();
        let found = self.read_chunk(w, full_chunks, &mut chunk);
        for slot in &mut chunk.as_slice_mut()[rem..] {
          *slot = T::default();
        }
        new_array.write_chunk(w, full_chunks, chunk, found);
      }
    }
    // UNDONE(git-57): Is this 0 cost in rust? MultiWayArray is noncopy, so I would expect move semantics here, but double check
    *self = new_array;
  }

  /// Reads from the subarray and index
  pub fn read_subarray(&mut self, subarray: usize, index: usize, out: &mut T) {
    debug_assert!(subarray < W, "Subarray index out of bounds");
    debug_assert!(index < self.n, "Index out of bounds");
    let chunk_len = LeafChunk::<T>::ELEMS;
    let mut chunk = LeafChunk::<T>::default();
    let _ = self.read_chunk(subarray, index / chunk_len, &mut chunk);
    if chunk_len == 1 {
      // Safety: single-element chunks always store `single: T`.
      *out = unsafe { chunk.single };
    } else {
      oblivious_read_index(chunk.as_slice(), index % chunk_len, out);
    }
  }

  /// Writes to the subarray and index
  pub fn write_subarray(&mut self, subarray: usize, index: usize, value: T) {
    debug_assert!(subarray < W, "Subarray index out of bounds");
    debug_assert!(index < self.n, "Index out of bounds");
    let chunk_len = LeafChunk::<T>::ELEMS;
    let chunk_idx = index / chunk_len;
    if chunk_len == 1 {
      self.write_chunk(subarray, chunk_idx, LeafChunk::from_single(value), true);
    } else {
      let sub_idx = index % chunk_len;
      let new_pos = sample_pos(&mut self.rng, self.data.max_n);
      let old_pos = self.pos_map[subarray].access_position(chunk_idx, new_pos);
      let real_index = Self::get_real_index(subarray, chunk_idx);
      self.data.update(old_pos, new_pos, real_index, |chunk| {
        oblivious_write_index(chunk.as_slice_mut(), sub_idx, value);
        (true, ())
      });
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
    debug_assert!(subarray < W, "Subarray index out of bounds");
    debug_assert!(index < self.n, "Index out of bounds");
    let chunk_len = LeafChunk::<T>::ELEMS;
    let chunk_idx = index / chunk_len;
    let new_pos = sample_pos(&mut self.rng, self.data.max_n);
    let old_pos = self.pos_map[subarray].access_position(chunk_idx, new_pos);
    let real_index = Self::get_real_index(subarray, chunk_idx);
    if chunk_len == 1 {
      self.data.update(old_pos, new_pos, real_index, |chunk| {
        // Safety: single-element chunks always store `single: T`.
        update_func(unsafe { &mut chunk.single })
      })
    } else {
      let sub_idx = index % chunk_len;
      self.data.update(old_pos, new_pos, real_index, |chunk| {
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
  }
}

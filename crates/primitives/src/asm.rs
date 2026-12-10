//! Assembly implementations of the `Cmov` trait.
//!
use crate::traits::{_Cmovbase, Cmov};

// UNDONE(git-20): Once rust generics support either specialization, negative trait bounds, or finalizations this can be turned into a generic.
// Until then, we have this ugly macro.
/// The shared body for cmov.
/// Any file that uses the macro should include be in a module that includes the bytemuck crate and should also include:
/// ```ignore
/// use rostl_primitives::{impl_cmov_for_pod, cmov_body, cxchg_body, traits::_Cmovbase};
/// ```
///
#[macro_export]
macro_rules! cmov_body {
  ($self:ident, $other:ident, $choice:ident) => {{
    let self_bytes = bytemuck::bytes_of_mut($self);
    let other_bytes = bytemuck::bytes_of($other);

    let mut i = 0;

    #[cfg(all(target_feature = "avx512f", target_feature = "avx512vl"))]
    {
      // Process in chunks of 64 bytes ([u8; 64])
      while i + 64 <= self_bytes.len() {
        let self_chunk_1 = &mut self_bytes[i..i + 64];
        let self_chunk: &mut [u8; 64] =
          unsafe { &mut *(self_chunk_1.as_mut_ptr() as *mut [u8; 64]) };
        let other_chunk_1 = &other_bytes[i..i + 64];
        let other_chunk: &[u8; 64] = unsafe { &*(other_chunk_1.as_ptr() as *const [u8; 64]) };

        self_chunk.cmov_base(&other_chunk, $choice);

        i += 64;
      }
    }

    // // Process in chunks of 32 bytes ([u8; 32])
    #[cfg(target_feature = "avx2")]
    {
      while i + 32 <= self_bytes.len() {
        let self_chunk_1 = &mut self_bytes[i..i + 32];
        let self_chunk: &mut [u8; 32] =
          unsafe { &mut *(self_chunk_1.as_mut_ptr() as *mut [u8; 32]) };
        let other_chunk_1 = &other_bytes[i..i + 32];
        let other_chunk: &[u8; 32] = unsafe { &*(other_chunk_1.as_ptr() as *const [u8; 32]) };

        self_chunk.cmov_base(&other_chunk, $choice);

        i += 32;
      }
    }

    #[cfg(target_feature = "sse2")]
    {
      while i + 16 <= self_bytes.len() {
        let self_chunk: &mut [u8; 16] =
          unsafe { &mut *(self_bytes.as_mut_ptr().add(i) as *mut [u8; 16]) };
        let other_chunk: &[u8; 16] = unsafe { &*(other_bytes.as_ptr().add(i) as *const [u8; 16]) };
        self_chunk.cmov_base(other_chunk, $choice);
        i += 16;
      }
    }

    // Process in chunks of 8 bytes (u64)
    while i + 8 <= self_bytes.len() {
      let self_ptr = unsafe { self_bytes.as_mut_ptr().add(i) as *mut u64 };
      let other_ptr = unsafe { other_bytes.as_ptr().add(i) as *const u64 };
      let mut self_u64 = unsafe { self_ptr.read_unaligned() };
      let other_u64 = unsafe { other_ptr.read_unaligned() };
      self_u64.cmov_base(&other_u64, $choice);
      unsafe { self_ptr.write_unaligned(self_u64) };
      i += 8;
    }

    // Process in chunks of 4 bytes (u32)
    while i + 4 <= self_bytes.len() {
      let self_ptr = unsafe { self_bytes.as_mut_ptr().add(i) as *mut u32 };
      let other_ptr = unsafe { other_bytes.as_ptr().add(i) as *const u32 };
      let mut self_u32 = unsafe { self_ptr.read_unaligned() };
      let other_u32 = unsafe { other_ptr.read_unaligned() };
      self_u32.cmov_base(&other_u32, $choice);
      unsafe { self_ptr.write_unaligned(self_u32) };
      i += 4;
    }

    while i + 2 <= self_bytes.len() {
      let self_ptr = unsafe { self_bytes.as_mut_ptr().add(i) as *mut u16 };
      let other_ptr = unsafe { other_bytes.as_ptr().add(i) as *const u16 };
      let mut self_u16 = unsafe { self_ptr.read_unaligned() };
      let other_u16 = unsafe { other_ptr.read_unaligned() };
      self_u16.cmov_base(&other_u16, $choice);
      unsafe { self_ptr.write_unaligned(self_u16) };
      i += 2;
    }

    // Process remaining u8.
    if i < self_bytes.len() {
      let self_u8 = &mut self_bytes[i];
      let other_u8 = other_bytes[i];
      self_u8.cmov_base(&other_u8, $choice);
    }
  }};
}

/// UNDONE(git-20)
/// Optimized cxchg
#[macro_export]
macro_rules! cxchg_body {
  ($self:ident, $other:ident, $choice:ident) => {{
    let self_bytes = bytemuck::bytes_of_mut($self);
    let other_bytes = bytemuck::bytes_of_mut($other);

    let mut i = 0;

    // Disabled: 2x [u8; 32] AVX2 is faster than 512-bit cxchg_base for 64B swaps on Zen 4.
    // #[cfg(all(target_feature = "avx512f", target_feature = "avx512vl"))]
    // {
    //   // Process in chunks of 64 bytes ([u8; 64])
    //   while i + 64 <= self_bytes.len() {
    //     let self_chunk: &mut [u8; 64] =
    //       unsafe { &mut *(self_bytes.as_mut_ptr().add(i) as *mut [u8; 64]) };
    //     let other_chunk: &mut [u8; 64] =
    //       unsafe { &mut *(other_bytes.as_mut_ptr().add(i) as *mut [u8; 64]) };
    //
    //     self_chunk.cxchg_base(other_chunk, $choice);
    //
    //     i += 64;
    //   }
    // }

    // Process in chunks of 32 bytes ([u8; 32])
    #[cfg(target_feature = "avx2")]
    {
      while i + 32 <= self_bytes.len() {
        let self_chunk: &mut [u8; 32] =
          unsafe { &mut *(self_bytes.as_mut_ptr().add(i) as *mut [u8; 32]) };
        let other_chunk: &mut [u8; 32] =
          unsafe { &mut *(other_bytes.as_mut_ptr().add(i) as *mut [u8; 32]) };

        self_chunk.cxchg_base(other_chunk, $choice);

        i += 32;
      }
    }

    #[cfg(target_feature = "sse2")]
    {
      // Process in chunks of 16 bytes ([u8; 16])
      while i + 16 <= self_bytes.len() {
        let self_chunk: &mut [u8; 16] =
          unsafe { &mut *(self_bytes.as_mut_ptr().add(i) as *mut [u8; 16]) };
        let other_chunk: &mut [u8; 16] =
          unsafe { &mut *(other_bytes.as_mut_ptr().add(i) as *mut [u8; 16]) };

        self_chunk.cxchg_base(other_chunk, $choice);
        i += 16;
      }
    }

    // Process in chunks of 8 bytes (u64)
    while i + 8 <= self_bytes.len() {
      let self_ptr = unsafe { self_bytes.as_mut_ptr().add(i) as *mut u64 };
      let other_ptr = unsafe { other_bytes.as_mut_ptr().add(i) as *mut u64 };
      let mut self_u64 = unsafe { self_ptr.read_unaligned() };
      let mut other_u64 = unsafe { other_ptr.read_unaligned() };
      self_u64.cxchg_base(&mut other_u64, $choice);
      unsafe {
        self_ptr.write_unaligned(self_u64);
        other_ptr.write_unaligned(other_u64);
      }
      i += 8;
    }

    // Process in chunks of 4 bytes (u32)
    while i + 4 <= self_bytes.len() {
      let self_ptr = unsafe { self_bytes.as_mut_ptr().add(i) as *mut u32 };
      let other_ptr = unsafe { other_bytes.as_mut_ptr().add(i) as *mut u32 };
      let mut self_u32 = unsafe { self_ptr.read_unaligned() };
      let mut other_u32 = unsafe { other_ptr.read_unaligned() };
      self_u32.cxchg_base(&mut other_u32, $choice);
      unsafe {
        self_ptr.write_unaligned(self_u32);
        other_ptr.write_unaligned(other_u32);
      }
      i += 4;
    }

    while i + 2 <= self_bytes.len() {
      let self_ptr = unsafe { self_bytes.as_mut_ptr().add(i) as *mut u16 };
      let other_ptr = unsafe { other_bytes.as_mut_ptr().add(i) as *mut u16 };
      let mut self_u16 = unsafe { self_ptr.read_unaligned() };
      let mut other_u16 = unsafe { other_ptr.read_unaligned() };
      self_u16.cxchg_base(&mut other_u16, $choice);
      unsafe {
        self_ptr.write_unaligned(self_u16);
        other_ptr.write_unaligned(other_u16);
      }
      i += 2;
    }

    // Process remaining u8.
    if i < self_bytes.len() {
      let self_u8 = &mut self_bytes[i];
      let other_u8 = &mut other_bytes[i];
      self_u8.cxchg_base(other_u8, $choice);
    }
  }};
}

/// Automatically implement the Cmov trait for a concrete type that is a pod.
///
#[macro_export]
macro_rules! impl_cmov_for_pod {
  // Concrete type case.
  ($ty:ty) => {
    impl Cmov for $ty
    where
      $ty: bytemuck::Pod,
    {
      #[inline]
      fn cmov(&mut self, other: &Self, choice: bool) {
        cmov_body!(self, other, choice);
      }
      #[inline]
      fn cxchg(&mut self, other: &mut Self, choice: bool) {
        cxchg_body!(self, other, choice);
      }
    }
  };
}

/// Automatically implement the Cmov trait for a generic type that is a pod.
/// usage:
/// ```ignore
/// impl_cmov_for_generic_pod!(Type<A1, A2...> [; where A1: ..., A2: ...])
/// ```
///
#[macro_export]
macro_rules! impl_cmov_for_generic_pod {
    // Case with no extra where clause.
    ($t:ident < $($gen:ident),* >) => {
        impl<$($gen),*> Cmov for $t<$($gen),*>
        where
            $t<$($gen),*>: bytemuck::Pod,
        {
            #[inline]
            fn cmov(&mut self, other: &Self, choice: bool) {
                cmov_body!(self, other, choice);
            }
            #[inline]
            fn cxchg(&mut self, other: &mut Self, choice: bool) {
              cxchg_body!(self, other, choice);
            }
        }
    };
    // Case with an extra where clause.
    ($t:ident < $($gen:ident),* >; where $($wc:tt)+) => {
        impl<$($gen),*> Cmov for $t<$($gen),*>
        where
            $t<$($gen),*>: bytemuck::Pod,
            $($wc)+
        {
            #[inline]
            fn cmov(&mut self, other: &Self, choice: bool) {
                cmov_body!(self, other, choice);
            }
            #[inline]
            fn cxchg(&mut self, other: &mut Self, choice: bool) {
              cxchg_body!(self, other, choice);
            }
        }
    };
}

impl_cmov_for_pod!(usize);
impl_cmov_for_pod!(u128);
impl_cmov_for_pod!(u64);
impl_cmov_for_pod!(u32);
impl_cmov_for_pod!(u16);
impl_cmov_for_pod!(u8);
impl_cmov_for_pod!(i128);
impl_cmov_for_pod!(i64);
impl_cmov_for_pod!(i32);
impl_cmov_for_pod!(i16);
impl_cmov_for_pod!(i8);

impl Cmov for bool {
  #[inline]
  #[allow(clippy::needless_bitwise_bool)]
  fn cmov(&mut self, other: &Self, choice: bool) {
    *self = (*self & !choice) | (*other & choice);
  }

  #[inline]
  fn cxchg(&mut self, other: &mut Self, choice: bool) {
    let c = *self;
    self.cmov(other, choice);
    other.cmov(&c, choice);
  }
}

impl<T> Cmov for [T]
where
  T: Cmov,
{
  fn cmov(&mut self, other: &Self, choice: bool) {
    assert!(self.len() == other.len(), "Slices must have the same length for cmov.");

    for (a, b) in self.iter_mut().zip(other.iter()) {
      a.cmov(b, choice);
    }
  }
  fn cxchg(&mut self, other: &mut Self, choice: bool) {
    assert!(self.len() == other.len(), "Slices must have the same length for cxchg.");

    for (a, b) in self.iter_mut().zip(other.iter_mut()) {
      a.cxchg(b, choice);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_cmov() {
    for choice in &[false, true] {
      let mut a = 0u64;
      let b = 0x12345678u64;
      a.cmov(&b, *choice);
      assert_eq!(a, if *choice { b } else { 0 });

      let mut a = 0u32;
      let b = 0x12345678u32;
      a.cmov(&b, *choice);
      assert_eq!(a, if *choice { b } else { 0 });

      let mut a = 0u16;
      let b = 0x1234u16;
      a.cmov(&b, *choice);
      assert_eq!(a, if *choice { b } else { 0 });

      let mut a = 0u8;
      let b = 0x12u8;
      a.cmov(&b, *choice);
      assert_eq!(a, if *choice { b } else { 0 });

      let mut a = [0u8; 10];
      let b = [1u8; 10];
      a.as_mut_slice().cmov(b.as_slice(), *choice);
      assert_eq!(a, if *choice { b } else { [0u8; 10] });
    }
  }

  #[repr(C, packed)]
  #[derive(Clone, Copy, PartialEq, Debug, bytemuck::Zeroable, bytemuck::Pod)]
  struct PodPair<A, B>(A, B);
  impl_cmov_for_generic_pod!(PodPair<A, B>; where A: bytemuck::Pod, B: bytemuck::Pod);

  #[repr(C)]
  #[derive(Clone, Copy, PartialEq, Debug, bytemuck::Zeroable, bytemuck::Pod)]
  struct Pod12([u32; 3]);
  impl_cmov_for_pod!(Pod12);

  #[repr(C)]
  #[derive(Clone, Copy, PartialEq, Debug, bytemuck::Zeroable, bytemuck::Pod)]
  struct Pod64([u64; 8]);
  impl_cmov_for_pod!(Pod64);

  #[repr(C)]
  #[derive(Clone, Copy, PartialEq, Debug, bytemuck::Zeroable, bytemuck::Pod)]
  struct Pod79([u8; 31], [u8; 31], [u8; 17]);
  impl_cmov_for_pod!(Pod79);

  #[repr(C)]
  #[derive(Clone, Copy, PartialEq, Debug, bytemuck::Zeroable, bytemuck::Pod)]
  struct Pod264([Pod64; 4], u64);
  impl_cmov_for_pod!(Pod264);

  #[repr(C)]
  #[derive(Clone, Copy, PartialEq, Debug, bytemuck::Zeroable, bytemuck::Pod)]
  struct Pod280([Pod64; 4], [u64; 3]);
  impl_cmov_for_pod!(Pod280);

  fn check_cmov_cxchg_roundtrip<T: Cmov + Copy + PartialEq + std::fmt::Debug>(a0: T, b0: T) {
    for choice in [false, true] {
      let mut a = a0;
      a.cmov(&b0, choice);
      assert_eq!(a, if choice { b0 } else { a0 });

      let mut a = a0;
      let mut b = b0;
      a.cxchg(&mut b, choice);
      if choice {
        assert_eq!(a, b0);
        assert_eq!(b, a0);
      } else {
        assert_eq!(a, a0);
        assert_eq!(b, b0);
      }
    }
  }

  #[test]
  fn test_cmov_cxchg_sizes_and_alignments() {
    check_cmov_cxchg_roundtrip(Pod12([1, 2, 3]), Pod12([4, 5, 6]));
    check_cmov_cxchg_roundtrip(
      PodPair([0x11u8; 16], [0x22u8; 1]),
      PodPair([0x33u8; 16], [0x44u8; 1]),
    );
    check_cmov_cxchg_roundtrip(
      Pod79([0x12; 31], [0x34; 31], [0x56; 17]),
      Pod79([0xAA; 31], [0xBB; 31], [0xCC; 17]),
    );
    check_cmov_cxchg_roundtrip(
      PodPair(Pod64([1; 8]), [2u64; 2]), // 80B (64 + 16)
      PodPair(Pod64([9; 8]), [8u64; 2]),
    );
    check_cmov_cxchg_roundtrip(
      PodPair(Pod64([1; 8]), [2u64; 3]), // 88B (64 + 16 + 8)
      PodPair(Pod64([9; 8]), [8u64; 3]),
    );
    check_cmov_cxchg_roundtrip(Pod264([Pod64([3; 8]); 4], 4), Pod264([Pod64([7; 8]); 4], 8));
    check_cmov_cxchg_roundtrip(
      Pod280([Pod64([5; 8]); 4], [6; 3]),
      Pod280([Pod64([9; 8]); 4], [1; 3]),
    );

    // Exercise unaligned SIMD/tail boundaries across all offsets 0..64.
    for offset in 0..64 {
      let mut buf_a = [0u8; 192];
      let mut buf_b = [0u8; 192];
      for i in 0..192 {
        buf_a[i] = i as u8;
        buf_b[i] = (i as u8).wrapping_add(100);
      }
      for choice in [false, true] {
        let mut a = buf_a;
        let b = buf_b;
        for j in 0..64 {
          let idx = offset + j;
          #[cfg(target_feature = "sse2")]
          {
            let pa16: &mut [u8; 16] = (&mut a[idx..idx + 16]).try_into().unwrap();
            let pb16: [u8; 16] = b[idx..idx + 16].try_into().unwrap();
            let (exp_a, exp_b) = if choice { (pb16, *pa16) } else { (*pa16, pb16) };
            let orig_a = *pa16;
            let mut pb_copy = pb16;
            pa16.cxchg_base(&mut pb_copy, choice);
            assert_eq!(*pa16, exp_a);
            assert_eq!(pb_copy, exp_b);
            *pa16 = orig_a;
          }

          #[cfg(target_feature = "avx2")]
          {
            let pa32: &mut [u8; 32] = (&mut a[idx..idx + 32]).try_into().unwrap();
            let pb32: [u8; 32] = b[idx..idx + 32].try_into().unwrap();
            let (exp_a, exp_b) = if choice { (pb32, *pa32) } else { (*pa32, pb32) };
            let orig_a = *pa32;
            let mut pb_copy = pb32;
            pa32.cxchg_base(&mut pb_copy, choice);
            assert_eq!(*pa32, exp_a);
            assert_eq!(pb_copy, exp_b);
            *pa32 = orig_a;
          }

          #[cfg(all(target_feature = "avx512f", target_feature = "avx512vl"))]
          {
            let pa64: &mut [u8; 64] = (&mut a[idx..idx + 64]).try_into().unwrap();
            let pb64: [u8; 64] = b[idx..idx + 64].try_into().unwrap();
            let (exp_a, exp_b) = if choice { (pb64, *pa64) } else { (*pa64, pb64) };
            let orig_a = *pa64;
            let mut pb_copy = pb64;
            pa64.cxchg_base(&mut pb_copy, choice);
            assert_eq!(*pa64, exp_a);
            assert_eq!(pb_copy, exp_b);
            *pa64 = orig_a;
          }
        }
        // Test unaligned 64B chunk cxchg across offset 0..64.
        let mut slice_a = PodPair([0u8; 32], [0u8; 32]);
        let mut slice_b = PodPair([0u8; 32], [0u8; 32]);
        bytemuck::bytes_of_mut(&mut slice_a).copy_from_slice(&a[offset..offset + 64]);
        bytemuck::bytes_of_mut(&mut slice_b).copy_from_slice(&b[offset..offset + 64]);
        let (orig_a, orig_b) = (slice_a, slice_b);
        slice_a.cxchg(&mut slice_b, choice);
        assert_eq!(slice_a, if choice { orig_b } else { orig_a });
        assert_eq!(slice_b, if choice { orig_a } else { orig_b });
      }
    }
  }
}

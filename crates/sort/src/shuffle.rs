//! Basic shuffling algorithm (tag + sort based).
use crate::bitonic::bitonic_payload_sort;
use rand::Rng;
use rostl_primitives::traits::Cmov;

/// Does a random shuffle of `arr` by adding a random tag to each element and sorting based on that tag.
pub fn shuffle<T>(arr: &mut [T])
where
  T: Cmov + Copy,
{
  if arr.len() <= 1 {
    return;
  }
  let mut keys = vec![0u64; arr.len()];
  rand::rng().fill(&mut keys[..]);
  bitonic_payload_sort(&mut keys, arr);
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_shuffle() {
    for sz in [100, 1000, 10000] {
      let mut arr: Vec<u32> = (0..sz as u32).collect();
      shuffle(&mut arr);
      assert_eq!(arr.len(), sz);
      arr.sort();
      for (i, v) in arr.iter().enumerate() {
        assert_eq!(*v, i as u32);
      }
    }
  }
}

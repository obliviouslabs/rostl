//! Represents a heap tree as an array and provides functions to access it.
//!
//! The tree is represented by a reverse lexicographical order binary tree.
//!                            0
//!                     1             2
//!                3         5    4       6
//! Path:          0         2    1       3

use crate::prelude::PositionType;
use assume::assume;

/// Represents a heap tree structure.
#[derive(Debug)]
pub struct HeapTree<T> {
  /// Actual storage container
  pub(crate) tree: Vec<T>,
  /// Height of the tree, public (tree with a single element has height 1)
  pub height: usize,
  /// Number of leaves in the tree (`1 <= num_leaves <= 2^(height - 1)`)
  pub num_leaves: usize,
  /// Raw index where bottom-level right-half (`side == 1`) leaves begin (`usize::MAX` if `height == 1`).
  right_bottom_start: usize,
  /// Unused node count skipped between bottom `side == 0` leaves and `side == 1` leaves.
  bottom_gap: usize,
}

impl<T> HeapTree<T>
where
  T: Default + Clone,
{
  /// Initialized a new heap tree with a certain height
  pub fn new(height: usize) -> Self {
    assert!(height > 0 && height < usize::BITS as usize);
    Self::with_leaves_with(1usize << (height - 1), T::default())
  }

  /// Initializes a new heap tree storing exactly `num_leaves` leaves (`2 * num_leaves - 1` nodes).
  pub fn with_leaves(num_leaves: usize) -> Self {
    Self::with_leaves_with(num_leaves, T::default())
  }
}

impl<T> HeapTree<T>
where
  T: Clone,
{
  /// Initialized a new heap tree with a certain height and a default value
  pub fn new_with(height: usize, default: T) -> Self {
    assert!(height > 0 && height < usize::BITS as usize);
    Self::with_leaves_with(1usize << (height - 1), default)
  }

  /// Initializes a new heap tree with `num_leaves` leaves and copies of `default`.
  pub fn with_leaves_with(num_leaves: usize, default: T) -> Self {
    assert!(num_leaves >= 1);
    let height = if num_leaves == 1 { 1 } else { (num_leaves - 1).ilog2() as usize + 2 };
    assert!(height < usize::BITS as usize);
    let (right_bottom_start, bottom_gap) = if height == 1 {
      (usize::MAX, 0)
    } else {
      let half = 1usize << (height - 2);
      (3 * half - 1, (half << 1) - num_leaves)
    };
    let tree = vec![default; 2 * num_leaves - 1];
    Self { tree, height, num_leaves, right_bottom_start, bottom_gap }
  }
}

impl<T> HeapTree<T> {
  /// Returns the number of nodes along `path` (`height` or `height - 1` for a partial bottom level).
  #[inline(always)]
  pub const fn path_len(&self, path: PositionType) -> usize {
    if self.height == 1 {
      1
    } else {
      let has_bottom = ((path as usize) | (1usize << (self.height - 2))) < self.num_leaves;
      (self.height - 1) + (has_bottom as usize)
    }
  }

  /// Get the index of a node at a certain depth and path
  #[inline(always)]
  pub const fn get_index(&self, depth: usize, path: PositionType) -> usize {
    debug_assert!(depth < self.height);
    let level_offset = (1usize << depth) - 1;
    let raw = level_offset + ((path as usize) & level_offset);
    let gap = if raw >= self.right_bottom_start { self.bottom_gap } else { 0 };
    raw - gap
  }

  /// Get a node of a certain path at a certain depth
  /// Reveals depth and path
  #[inline]
  pub fn get_path_at_depth(&self, depth: usize, path: PositionType) -> &T {
    let index = self.get_index(depth, path);
    assume!(unsafe: index < self.tree.len());
    &self.tree[index]
  }

  /// Get a node of a certain path at a certain depth
  /// Reveals depth and path
  #[inline]
  pub fn get_path_at_depth_mut(&mut self, depth: usize, path: PositionType) -> &mut T {
    let index = self.get_index(depth, path);
    assume!(unsafe: index < self.tree.len());
    &mut self.tree[index]
  }

  /// Given a path and a node at certain depth, return the other child of that node's parent.
  pub fn get_sibling(&self, depth: usize, path: PositionType) -> &T {
    let new_path = path ^ (1 << (depth - 1));
    self.get_path_at_depth(depth, new_path)
  }
}

#[cfg(test)]
mod tests {
  use crate::prelude::PositionType;

  fn print_depth_pos_index(height: usize, depth: usize, path: PositionType) {
    debug_assert!(depth < height);
    let level_offset = (1 << depth) - 1;
    let mask = level_offset as PositionType;
    let _ret = level_offset + (path & mask) as usize;
  }
  #[test]
  fn print_heap_tree_info() {
    for depth in 0..3 {
      for path in 0..4 {
        print_depth_pos_index(3, depth, path);
      }
    }
  }

  #[test]
  fn test_with_leaves_bijection() {
    use super::HeapTree;
    for num_leaves in 1..=17 {
      let mut t = HeapTree::<usize>::with_leaves(num_leaves);
      let expected_nodes = 2 * num_leaves - 1;
      assert_eq!(t.tree.len(), expected_nodes);
      for (i, slot) in t.tree.iter_mut().enumerate() {
        *slot = i;
      }
      let mut leaves = Vec::with_capacity(num_leaves);
      for path in 0..num_leaves as PositionType {
        let plen = t.path_len(path);
        assert!(plen == t.height || (t.height > 1 && plen == t.height - 1));
        for d in 0..plen {
          let idx = t.get_index(d, path);
          assert!(idx < expected_nodes);
          if d >= 1 {
            let sib = *t.get_sibling(d, path);
            assert!(sib < expected_nodes && sib != idx);
          }
        }
        leaves.push(t.get_index(plen - 1, path));
      }
      leaves.sort_unstable();
      leaves.dedup();
      assert_eq!(leaves.len(), num_leaves);
    }
  }
}

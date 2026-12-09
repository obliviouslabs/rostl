//! Some generic utils that should probably be in another module

/// Syntactic sugar for `arr.cswap(i,i,a[i]>a[j])`
#[macro_export]
macro_rules! CSWAP {
  ($arr:expr, $i:expr, $j:expr) => {
    $arr.cswap($i, $j, $arr[$i] > $arr[$j]);
  };
}

pub(crate) const PAR_MIN_CHUNK: usize = 512;

pub(crate) const fn par_depth(len: usize, max_threads: usize) -> usize {
  let cap = if max_threads < rostl_primitives::sharded_utils::MAX_SHARDS {
    max_threads
  } else {
    rostl_primitives::sharded_utils::MAX_SHARDS
  };
  let mut depth = 0;
  while (1usize << (depth + 1)) <= cap && (len >> (depth + 1)) >= PAR_MIN_CHUNK {
    depth += 1;
  }
  depth
}

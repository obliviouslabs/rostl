//! Shared utilities for parallel task execution and disjoint shard access.

use kanal::{bounded, Receiver, Sender};
use std::{
  marker::PhantomData,
  sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc, Barrier,
  },
  thread,
};

/// Maximum number of concurrent shards supported by [`ShardBuf`].
pub const MAX_SHARDS: usize = u64::BITS as usize;

/// Executes independent indexed tasks concurrently across up to [`Self::max_threads`] threads.
pub trait ParRunner {
  /// Maximum number of concurrent tasks supported by this runner.
  fn max_threads(&self) -> usize;

  /// Runs `f(task_id)` for each `task_id` in `0..num_tasks` and blocks until all complete.
  fn par_for<F>(&mut self, num_tasks: usize, f: F)
  where
    F: Fn(usize) + Sync;
}

/// Parallel runner backed by [`std::thread::scope`] with a configurable thread cap.
#[derive(Debug, Clone, Copy)]
pub struct ScopedParRunner(
  /// Maximum number of concurrent threads.
  pub usize,
);

impl ParRunner for ScopedParRunner {
  #[inline]
  fn max_threads(&self) -> usize {
    self.0
  }

  fn par_for<F>(&mut self, num_tasks: usize, f: F)
  where
    F: Fn(usize) + Sync,
  {
    if num_tasks <= 1 {
      if num_tasks == 1 {
        f(0);
      }
      return;
    }
    let f = &f;
    std::thread::scope(|s| {
      for id in 1..num_tasks {
        s.spawn(move || f(id));
      }
      f(0);
    });
  }
}

/// Contiguous slice partitioned into up to [`MAX_SHARDS`] disjoint segments.
///
/// Each shard index `pid` may be claimed at most once per epoch via [`Self::shard`] or
/// [`Self::shard_mut`], using an `AtomicU64` bitmask to enforce disjointness at runtime
/// without extra synchronization or requiring `T: Sync`.
pub struct ShardBuf<'a, T> {
  ptr: *mut T,
  /// Per-shard length when `tree_depth == u8::MAX`, or total slice length for binary-tree splits.
  len_param: usize,
  num_shards: u16,
  /// `u8::MAX` for uniform shards; `0..=6` for binary-tree split depth.
  tree_depth: u8,
  writable: bool,
  claimed: AtomicU64,
  _marker: PhantomData<&'a mut [T]>,
}

// Safety: each shard index `pid` can only be claimed once per epoch, yielding disjoint `&[T]` or
// `&mut [T]` borrows that never alias across threads, so `T: Send` suffices.
unsafe impl<T: Send> Send for ShardBuf<'_, T> {}
unsafe impl<T: Send> Sync for ShardBuf<'_, T> {}

impl<T> std::fmt::Debug for ShardBuf<'_, T> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ShardBuf")
      .field("ptr", &self.ptr)
      .field("len_param", &self.len_param)
      .field("num_shards", &self.num_shards)
      .field("tree_depth", &self.tree_depth)
      .field("writable", &self.writable)
      .finish()
  }
}

impl<'a, T> ShardBuf<'a, T> {
  /// Wraps `slice` as `num_shards` disjoint mutable shards of equal length.
  ///
  /// # Panics
  /// Panics if `num_shards == 0`, `num_shards > MAX_SHARDS`, or `slice.len()` is not divisible by `num_shards`.
  pub fn new(slice: &'a mut [T], num_shards: usize) -> Self {
    assert!(num_shards > 0 && num_shards <= MAX_SHARDS, "num_shards must be in 1..={MAX_SHARDS}");
    assert!(
      slice.len() % num_shards == 0,
      "slice len {} not divisible by {num_shards}",
      slice.len()
    );
    Self {
      ptr: slice.as_mut_ptr(),
      len_param: slice.len() / num_shards,
      num_shards: num_shards as u16,
      tree_depth: u8::MAX,
      writable: true,
      claimed: AtomicU64::new(0),
      _marker: PhantomData,
    }
  }

  /// Wraps `slice` as `num_shards` disjoint read-only shards of equal length.
  ///
  /// # Panics
  /// Panics if `num_shards == 0`, `num_shards > MAX_SHARDS`, or `slice.len()` is not divisible by `num_shards`.
  pub fn from_slice(slice: &'a [T], num_shards: usize) -> Self {
    assert!(num_shards > 0 && num_shards <= MAX_SHARDS, "num_shards must be in 1..={MAX_SHARDS}");
    assert!(
      slice.len() % num_shards == 0,
      "slice len {} not divisible by {num_shards}",
      slice.len()
    );
    Self {
      ptr: slice.as_ptr().cast_mut(),
      len_param: slice.len() / num_shards,
      num_shards: num_shards as u16,
      tree_depth: u8::MAX,
      writable: false,
      claimed: AtomicU64::new(0),
      _marker: PhantomData,
    }
  }

  /// Wraps `slice` as `1 << depth` disjoint mutable shards obtained by recursively calling
  /// `split_at_mut(len / 2)` for `depth` levels.
  ///
  /// # Panics
  /// Panics if `1 << depth > MAX_SHARDS`.
  pub fn from_binary_tree(slice: &'a mut [T], depth: usize) -> Self {
    assert!(depth < u32::BITS as usize, "binary-tree depth {depth} too large");
    let num_shards = 1usize << depth;
    assert!(num_shards <= MAX_SHARDS, "depth {depth} exceeds MAX_SHARDS={MAX_SHARDS}");
    Self {
      ptr: slice.as_mut_ptr(),
      len_param: slice.len(),
      num_shards: num_shards as u16,
      tree_depth: depth as u8,
      writable: true,
      claimed: AtomicU64::new(0),
      _marker: PhantomData,
    }
  }

  /// Returns the number of disjoint shards in this buffer.
  #[inline]
  pub const fn num_shards(&self) -> usize {
    self.num_shards as usize
  }

  fn claim_range(&self, pid: usize) -> (usize, usize) {
    assert!(pid < self.num_shards as usize, "shard index {pid} out of bounds");
    let bit = 1u64 << pid;
    let prev = self.claimed.fetch_or(bit, Ordering::AcqRel);
    assert!(prev & bit == 0, "shard {pid} already claimed");

    if self.tree_depth == u8::MAX {
      return (pid * self.len_param, self.len_param);
    }

    let mut start = 0usize;
    let mut len = self.len_param;
    for shift in (0..self.tree_depth).rev() {
      let half = len / 2;
      if (pid >> shift) & 1 == 1 {
        start += half;
        len -= half;
      } else {
        len = half;
      }
    }
    (start, len)
  }

  /// Claims and returns the read-only slice for shard `pid`.
  ///
  /// # Panics
  /// Panics if `pid >= self.num_shards()` or if shard `pid` was already claimed in this epoch.
  pub fn shard(&self, pid: usize) -> &[T] {
    let (start, len) = self.claim_range(pid);
    // Safety: `claim_range` enforces single claim and bounds within the original slice.
    unsafe { std::slice::from_raw_parts(self.ptr.cast_const().add(start), len) }
  }

  /// Claims and returns the exclusive mutable slice for shard `pid`.
  ///
  /// # Panics
  /// Panics if constructed via [`Self::from_slice`], if `pid >= self.num_shards()`, or if shard `pid`
  /// was already claimed in this epoch.
  #[allow(clippy::mut_from_ref)]
  pub fn shard_mut(&self, pid: usize) -> &mut [T] {
    assert!(self.writable, "cannot borrow mutable shard from read-only ShardBuf");
    let (start, len) = self.claim_range(pid);
    // Safety: `writable` implies `&'a mut [T]` provenance and `claim_range` enforces disjointness.
    unsafe { std::slice::from_raw_parts_mut(self.ptr.add(start), len) }
  }

  /// Clears all shard claim flags so the buffer can be reused in a subsequent epoch.
  pub fn reset(&mut self) {
    *self.claimed.get_mut() = 0;
  }
}

/// Type-erased borrowed task targeting worker state `S` without heap-allocating `Box<dyn Fn>`.
struct ErasedTask<S> {
  data: *const (),
  call: unsafe fn(*const (), &mut S, usize),
}

impl<S> Clone for ErasedTask<S> {
  fn clone(&self) -> Self {
    *self
  }
}
impl<S> Copy for ErasedTask<S> {}
// Safety: constructed only from `&F` where `F: Sync`, synchronized by WorkerPool barriers.
unsafe impl<S> Send for ErasedTask<S> {}

impl<S> ErasedTask<S> {
  const fn new<F: Fn(&mut S, usize) + Sync>(f: &F) -> Self {
    unsafe fn trampoline<S, F: Fn(&mut S, usize) + Sync>(
      data: *const (),
      state: &mut S,
      id: usize,
    ) {
      let func = unsafe { &*data.cast::<F>() };
      func(state, id);
    }
    Self { data: std::ptr::from_ref(f).cast::<()>(), call: trampoline::<S, F> }
  }

  /// # Safety
  /// Caller must ensure `data` outlives this call and no conflicting borrows exist.
  unsafe fn run(self, state: &mut S, id: usize) {
    unsafe { (self.call)(self.data, state, id) };
  }
}

enum WorkerCmd<S> {
  Task { task: ErasedTask<S>, id: usize },
  Shutdown,
}

/// Decrements `pending` on drop (even if a task unwinds) and wakes `done_tx` when it hits zero.
struct TaskDoneGuard<'a> {
  pending: &'a AtomicUsize,
  done_tx: &'a Sender<()>,
}

impl Drop for TaskDoneGuard<'_> {
  fn drop(&mut self) {
    if self.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
      let _ = self.done_tx.send(());
    }
  }
}

struct WaitGuard<'a>(&'a Receiver<()>);

impl Drop for WaitGuard<'_> {
  fn drop(&mut self) {
    let _ = self.0.recv();
  }
}

struct Worker<S> {
  tx: Sender<WorkerCmd<S>>,
  join_handle: Option<thread::JoinHandle<()>>,
}

impl<S: 'static> Worker<S> {
  fn new<I>(
    pid: usize,
    init: Arc<I>,
    startup_barrier: Arc<Barrier>,
    pending: Arc<AtomicUsize>,
    done_tx: Sender<()>,
  ) -> Self
  where
    I: Fn(usize) -> S + Send + Sync + 'static,
  {
    let (tx, rx) = bounded(1);
    let join_handle = thread::Builder::new()
      .name(format!("worker-{pid}"))
      .spawn(move || {
        startup_barrier.wait();
        let mut state = init(pid);
        drop(init);

        while let Ok(cmd) = rx.recv() {
          match cmd {
            WorkerCmd::Task { task, id } => {
              let _guard = TaskDoneGuard { pending: &pending, done_tx: &done_tx };
              // Safety: pool blocks until all dispatched `Task` runs signal `done_rx`.
              unsafe { task.run(&mut state, id) };
            }
            WorkerCmd::Shutdown => break,
          }
        }
      })
      .expect("failed to spawn worker thread");

    Self { tx, join_handle: Some(join_handle) }
  }
}

impl<S> Drop for Worker<S> {
  fn drop(&mut self) {
    let _ = self.tx.send(WorkerCmd::Shutdown);
    if let Some(handle) = self.join_handle.take() {
      let _ = handle.join();
    }
  }
}

/// Fixed pool of `P` persistent worker threads, each owning local state `S`.
pub struct WorkerPool<S, const P: usize> {
  workers: [Worker<S>; P],
  pending: Arc<AtomicUsize>,
  done_rx: Receiver<()>,
}

impl<S, const P: usize> std::fmt::Debug for WorkerPool<S, P> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("WorkerPool").field("workers", &P).finish()
  }
}

impl<S: 'static, const P: usize> WorkerPool<S, P> {
  /// Spawns `P` persistent workers, initializing worker `pid`'s local state via `init(pid)`.
  pub fn new<I>(init: I) -> Self
  where
    I: Fn(usize) -> S + Send + Sync + 'static,
  {
    const { assert!(P > 0 && P < MAX_SHARDS, "WorkerPool requires 1 <= P < MAX_SHARDS") };
    let init = Arc::new(init);
    let startup = Arc::new(Barrier::new(P + 1));
    let pending = Arc::new(AtomicUsize::new(0));
    let (done_tx, done_rx) = bounded::<()>(1);
    let workers = std::array::from_fn(|pid| {
      Worker::new(pid, init.clone(), startup.clone(), pending.clone(), done_tx.clone())
    });
    startup.wait();
    Self { workers, pending, done_rx }
  }

  /// Runs `f(&mut state, pid)` across all `P` workers in parallel and blocks until all finish.
  pub fn exec_all<F>(&mut self, f: F)
  where
    F: Fn(&mut S, usize) + Sync,
  {
    self.pending.store(P, Ordering::Release);
    let task = ErasedTask::new(&f);
    for (pid, worker) in self.workers.iter().enumerate() {
      worker.tx.send(WorkerCmd::Task { task, id: pid }).unwrap();
    }
    self.done_rx.recv().unwrap();
  }
}

impl<S: 'static, const P: usize> ParRunner for WorkerPool<S, P> {
  #[inline]
  fn max_threads(&self) -> usize {
    P + 1
  }

  fn par_for<F>(&mut self, num_tasks: usize, f: F)
  where
    F: Fn(usize) + Sync,
  {
    if num_tasks <= 1 {
      if num_tasks == 1 {
        f(0);
      }
      return;
    }
    assert!(num_tasks <= P + 1);
    let worker_tasks = num_tasks - 1;
    self.pending.store(worker_tasks, Ordering::Release);
    let task_fn = |_: &mut S, task_id: usize| f(task_id);
    let task = ErasedTask::new(&task_fn);
    for task_id in 1..num_tasks {
      self.workers[task_id - 1].tx.send(WorkerCmd::Task { task, id: task_id }).unwrap();
    }
    let _wait = WaitGuard(&self.done_rx);
    f(0);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn collect_recursive_ranges<T>(slice: &mut [T], depth: usize, out: &mut Vec<(*const T, usize)>) {
    if depth == 0 {
      out.push((slice.as_ptr(), slice.len()));
      return;
    }
    let half = slice.len() / 2;
    let (l, r) = slice.split_at_mut(half);
    collect_recursive_ranges(l, depth - 1, out);
    collect_recursive_ranges(r, depth - 1, out);
  }

  #[test]
  fn shard_buf_and_worker_pool_roundtrip() {
    let mut pool = WorkerPool::<usize, 4>::new(|pid| pid * 10);
    let src = [1usize, 2, 3, 4, 5, 6, 7, 8];
    let mut dst = [0usize; 8];

    {
      let src_buf = ShardBuf::from_slice(&src, 4);
      let mut dst_buf = ShardBuf::new(&mut dst, 4);
      pool.exec_all(|state, pid| {
        let inp = src_buf.shard(pid);
        let out = dst_buf.shard_mut(pid);
        for (o, &i) in out.iter_mut().zip(inp) {
          *o = i + *state;
        }
      });
      dst_buf.reset();
      pool.exec_all(|state, pid| {
        for x in dst_buf.shard_mut(pid) {
          *x += *state;
        }
      });
    }
    assert_eq!(dst, [1, 2, 23, 24, 45, 46, 67, 68]);

    let hits = [const { AtomicUsize::new(0) }; 5];
    pool.par_for(5, |tid| {
      hits[tid].fetch_add(1, Ordering::Relaxed);
    });
    assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1));
  }

  #[test]
  fn binary_tree_shards_match_recursive_split() {
    for total_len in [0usize, 1, 11, 37, 333] {
      let mut arr = vec![0usize; total_len];
      for depth in 0..=4 {
        let mut expected = Vec::new();
        collect_recursive_ranges(&mut arr, depth, &mut expected);
        let buf = ShardBuf::from_binary_tree(&mut arr, depth);
        assert_eq!(buf.num_shards(), expected.len());
        for (pid, &(exp_ptr, exp_len)) in expected.iter().enumerate() {
          let shard = buf.shard_mut(pid);
          assert_eq!(shard.as_ptr(), exp_ptr);
          assert_eq!(shard.len(), exp_len);
        }
      }
    }
  }

  #[test]
  #[should_panic(expected = "read-only")]
  fn shard_mut_on_readonly_panics() {
    let data = [1u32, 2, 3, 4];
    let buf = ShardBuf::from_slice(&data, 2);
    let _ = buf.shard_mut(0);
  }

  #[test]
  #[should_panic(expected = "already claimed")]
  fn double_claim_panics() {
    let mut data = [1u32, 2, 3, 4];
    let buf = ShardBuf::new(&mut data, 2);
    let _ = buf.shard(1);
    let _ = buf.shard_mut(1);
  }
}

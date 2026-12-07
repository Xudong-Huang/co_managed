//! Create managed sub coroutines for the [`may`] coroutine runtime.
//!
//! A [`Manager`] owns a dynamic set of child coroutines. Dropping the manager
//! cancels every child that is still running and waits for all of them to
//! finish, while a child that exits on its own removes itself from the manager
//! immediately. Unlike a scoped spawn, the parent does not wait for its
//! children while it is running.
//!
//! The project README, included below, is the crate-level guide with a complete
//! example and notes on cancellation.

#![doc = include_str!("../README.md")]
#![warn(missing_docs)]

use may::coroutine;
use parking_lot::Mutex;
use slab::Slab;
use thread_local::ThreadLocal;

use std::sync::Arc;
use std::time::{Duration, Instant};

type CoSlab = Slab<Option<coroutine::JoinHandle<()>>>;
type Shard = Arc<Mutex<CoSlab>>;

/// A collection of managed sub coroutines.
///
/// Every coroutine spawned with [`add`](Manager::add) or
/// [`add_unsafe`](Manager::add_unsafe) is tracked by the manager until it
/// finishes. Tracking is dynamic: a coroutine that exits removes itself, so a
/// long-lived manager does not accumulate finished coroutines. Sub coroutines
/// are tracked in thread-local sharded slabs protected by per-shard mutexes, so
/// `add` may be called concurrently from several threads or coroutines without
/// a global lock.
///
/// Dropping the manager cancels every coroutine that is still running and
/// blocks until all of them have finished. This ties the lifetime of the child
/// coroutines to the owner of the manager.
///
/// # Cancellation
///
/// Cancellation is cooperative: a sub coroutine is unwound at its next
/// cancellation point (a `may` yield, sleep, or I/O operation). A sub
/// coroutine that never reaches such a point cannot be cancelled, and dropping
/// the manager blocks until it does.
///
/// # Panics
///
/// A panic in a sub coroutine unwinds only that coroutine and is not
/// propagated through the manager. Its entry is removed just as it is on
/// normal completion.
///
/// # Deadlocks
///
/// Do not drop a manager from inside one of its own sub coroutines: teardown
/// waits for every tracked coroutine, including the caller, and would block
/// forever.
#[derive(Default)]
pub struct Manager {
    shards: ThreadLocal<Shard>,
}

impl Manager {
    /// Creates a new, empty manager.
    ///
    /// # Examples
    ///
    /// ```
    /// use co_managed::Manager;
    ///
    /// let manager = Manager::new();
    /// manager.add(|| {
    ///     // runs as a managed sub coroutine
    /// });
    /// ```
    pub fn new() -> Self {
        Manager {
            shards: ThreadLocal::new(),
        }
    }

    fn spawn_managed<F>(&self, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        // Register the sub coroutine before spawning it. If we registered it
        // from inside the coroutine instead, a manager dropped right after
        // `add` could observe empty shards and leak the child.
        let shard = self.shards.get_or(|| Arc::new(Mutex::new(Slab::new())));
        let key = shard.lock().insert(None);
        let child_shard = Arc::clone(shard);

        let co = unsafe {
            coroutine::Builder::new().spawn(move || {
                let _sub_co = SubCo {
                    shard: child_shard,
                    key,
                };
                f();
            })
        };

        match co {
            // Setup the JoinHandle. Because only this thread inserts into
            // `shard` and `Builder::spawn` does not yield, `key` cannot be
            // reused before this call returns. If the child already finished
            // and `SubCo::drop` removed `key`, simply drop `co`.
            Ok(co) => {
                if let Some(slot) = shard.lock().get_mut(key) {
                    *slot = Some(co);
                }
            }
            Err(err) => {
                // No coroutine was started, so drop the registration.
                shard.lock().remove(key);
                panic!("failed to spawn sub coroutine: {err}");
            }
        }
    }

    /// Spawns `f` as a new managed sub coroutine.
    ///
    /// The closure runs on a new `may` coroutine. It is registered with this
    /// manager before the coroutine is spawned, so once `add` returns the
    /// manager is guaranteed to track it; dropping the manager immediately
    /// afterwards still cancels the sub coroutine. When `f` returns, panics, or
    /// is cancelled, the sub coroutine removes itself from the manager.
    ///
    /// This method returns immediately and does not wait for `f`. The sub
    /// coroutine runs until it finishes on its own or until the manager is
    /// dropped, at which point it is cancelled.
    ///
    /// # Panics
    ///
    /// Panics if the coroutine cannot be spawned.
    ///
    /// # Examples
    ///
    /// ```
    /// use co_managed::Manager;
    /// use may::coroutine;
    /// use std::time::Duration;
    ///
    /// let manager = Manager::new();
    ///
    /// manager.add(|| loop {
    ///     coroutine::sleep(Duration::from_millis(100));
    /// });
    ///
    /// // The child was registered before `add` returned, so dropping the
    /// // manager here cancels and joins it.
    /// drop(manager);
    /// ```
    pub fn add<F>(&self, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.spawn_managed(f);
    }

    /// Spawns `f` as a managed sub coroutine, allowing it to borrow data that
    /// is not `'static`.
    ///
    /// This is the `unsafe` counterpart of [`add`](Manager::add). The closure
    /// is erased to `'static` and spawned on a coroutine, so the compiler can
    /// no longer check that everything it borrows stays alive for as long as
    /// the coroutine runs.
    ///
    /// Prefer [`add`](Manager::add) whenever the closure can be made
    /// `'static`, for example by moving owned data into it.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that every reference borrowed by `f` stays
    /// valid until the spawned sub coroutine has finished. In practice this
    /// requires that:
    ///
    /// * the manager is dropped before the borrowed data is dropped, and the
    ///   manager is not leaked (for example with [`std::mem::forget`]), since
    ///   dropping the manager is what guarantees that the sub coroutine has
    ///   finished;
    /// * the sub coroutine does not outlive the borrowed data, keeping
    ///   cancellation points in mind: cancellation is cooperative, so a
    ///   coroutine that never yields may keep running for longer than expected
    ///   (see the cancellation notes on [`Manager`]).
    ///
    /// Violating these requirements lets the sub coroutine access dangling
    /// references, which is undefined behavior.
    ///
    /// # Panics
    ///
    /// Panics if the coroutine cannot be spawned.
    pub unsafe fn add_unsafe<'a, F>(&self, f: F)
    where
        F: FnOnce() + Send + 'a,
    {
        let closure: Box<dyn FnOnce() + Send + 'a> = Box::new(f);
        let closure: Box<dyn FnOnce() + Send> = std::mem::transmute(closure);

        self.spawn_managed(closure);
    }
}

impl Drop for Manager {
    // when parent exit would call this drop
    fn drop(&mut self) {
        // Every child is registered before `add` returns, and the manager
        // cannot be dropped while an `add` borrow is outstanding, so the shards
        // are complete here and no new entries can appear during teardown.

        let mut sub_coroutines = Vec::new();
        // Cancel every child before waiting for any of them to finish.
        // Drop each shard lock before `co.wait()` so finishing children can
        // remove their entries in `SubCo::drop` without deadlocking.
        for shard in self.shards.iter_mut() {
            let mut guard = shard.lock();
            for (_, slot) in guard.iter_mut() {
                if let Some(co) = slot.take() {
                    unsafe { co.coroutine().cancel() };
                    sub_coroutines.push(co);
                }
            }
        }

        // Wait for all children to finish after sending cancellation.
        //
        // In normal teardown (non-cancelled parent or OS thread), `co.wait()`
        // blocks until the child finishes, which runs `SubCo::drop` and unlinks
        // its entry before `Join::trigger()` wakes us.
        //
        // However, when `Manager::drop` runs while unwinding a *cancelled*
        // parent coroutine, `may`'s `yield_with` sees `cancel.is_canceled()`
        // and returns immediately without parking (and `yield_back` suppresses
        // re-panicking because `thread::panicking()` is true). In that case
        // `co.wait()` is a no-op, so children may still be running here.
        for co in sub_coroutines {
            co.wait();
        }

        // Wait until every remaining child has finished and dropped its `SubCo`
        // guard. Because `coroutine::yield_now()` and `coroutine::sleep()` also
        // short-circuit through `yield_with` when the parent coroutine's cancel
        // flag is set, using them here would turn this loop into a 100%-CPU
        // busy spin during parent cancellation. Use `std::thread` yield/sleep
        // so teardown genuinely backs off instead of busy-waiting.
        //
        // Note: `std::thread::sleep` parks the worker OS thread rather than
        // scheduling other coroutines on it, so a cancelled parent on a
        // single-worker `may` runtime (`workers == 1`) cannot yield to
        // unfinished children on the same worker (`may` exposes no public API
        // to bypass `yield_with`'s cancel check during unwind).
        const SPIN_RETRIES: u32 = 1000;
        const SLEEP_INTERVAL: Duration = Duration::from_millis(1);
        const WARN_INTERVAL: Duration = Duration::from_secs(2);

        let start = Instant::now();
        let mut last_warn = start;
        let mut retries = 0;

        loop {
            let remaining = self
                .shards
                .iter_mut()
                .map(|shard| shard.lock().len())
                .sum::<usize>();

            if remaining == 0 {
                break;
            }

            if retries < SPIN_RETRIES {
                std::thread::yield_now();
                retries += 1;
            } else {
                std::thread::sleep(SLEEP_INTERVAL);
            }

            let now = Instant::now();
            if now.duration_since(last_warn) >= WARN_INTERVAL {
                last_warn = now;
                eprintln!(
                    "co_managed: warning: manager teardown has been waiting for {remaining} sub \
                     coroutine(s) to unregister for {:?}",
                    now.duration_since(start),
                );
            }
        }
    }
}

/// A guard that keeps a running sub coroutine tracked by its [`Manager`].
///
/// [`Manager::add`] and [`Manager::add_unsafe`] create one of these inside
/// every spawned sub coroutine. It is dropped when the coroutine finishes,
/// whether normally, by panicking, or by being cancelled. Dropping the guard
/// removes the coroutine's entry from its shard, so a later teardown will not
/// visit it.
///
/// Values of this type are created by the crate and cannot be constructed
/// directly.
pub struct SubCo {
    shard: Shard,
    key: usize,
}

impl Drop for SubCo {
    // when the sub coroutine finished will trigger this drop
    fn drop(&mut self) {
        self.shard.lock().remove(self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use may::go;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// Dropping a manager immediately after `add` must still cancel the child,
    /// even if the spawned coroutine has not started yet.
    #[test]
    fn drop_immediately_after_add_cancels_child() {
        for _ in 0..100 {
            let dropped = Arc::new(AtomicBool::new(false));
            let flag = dropped.clone();

            let manager = Manager::new();
            manager.add(move || {
                struct Guard(Arc<AtomicBool>);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::SeqCst);
                    }
                }
                let _guard = Guard(flag);
                loop {
                    coroutine::sleep(Duration::from_millis(1));
                }
            });

            drop(manager);
            assert!(
                dropped.load(Ordering::SeqCst),
                "child was not cancelled by drop"
            );
        }
    }

    /// Teardown must cancel every child even when many are added in a burst.
    #[test]
    fn drop_cancels_many_children() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let manager = Manager::new();

        for _ in 0..100 {
            let counter = dropped.clone();
            manager.add(move || {
                struct Guard(Arc<AtomicUsize>);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.0.fetch_add(1, Ordering::SeqCst);
                    }
                }
                let _guard = Guard(counter);
                loop {
                    coroutine::sleep(Duration::from_millis(1));
                }
            });
        }

        drop(manager);
        assert_eq!(dropped.load(Ordering::SeqCst), 100);
    }

    #[test]
    fn thread_exit() {
        let manager = Manager::new();
        struct Dummy(usize);
        impl Drop for Dummy {
            fn drop(&mut self) {
                println!("co dropped, id={}", self.0);
            }
        }
        for i in 0..10 {
            manager.add(move || {
                let d = Dummy(i);
                println!("sub started, id = {}", d.0);
                loop {
                    coroutine::sleep(Duration::from_millis(10));
                }
            });
        }
        coroutine::sleep(Duration::from_millis(100));
        println!("parent started");
        drop(manager);
        println!("parent exit");
    }

    #[test]
    fn coroutine_cancel() {
        let j = go!(|| {
            println!("parent started");
            let manager = Manager::new();
            struct Dummy(usize);
            impl Drop for Dummy {
                fn drop(&mut self) {
                    println!("co dropped, id={}", self.0);
                }
            }
            for i in 0..10 {
                manager.add(move || {
                    let d = Dummy(i);
                    println!("sub started, id = {}", d.0);
                    loop {
                        coroutine::sleep(Duration::from_millis(10));
                    }
                });
            }
            coroutine::park();
        });

        coroutine::sleep(Duration::from_millis(100));
        unsafe { j.coroutine().cancel() };
        j.wait();
        println!("parent exit");
    }

    /// Children that finish immediately (potentially before `spawn` returns on
    /// the parent) must unregister cleanly without leaving entries behind.
    #[test]
    fn fast_finishing_children_unregister() {
        let completed = Arc::new(AtomicUsize::new(0));
        let mut manager = Manager::new();

        for _ in 0..500 {
            let counter = completed.clone();
            manager.add(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
        }

        // Wait until all children have completed on their own.
        while completed.load(Ordering::SeqCst) < 500 {
            std::thread::yield_now();
        }
        // Wait briefly for `SubCo::drop` on worker threads to drain shards.
        while !manager.shards.iter_mut().all(|s| s.lock().is_empty()) {
            std::thread::yield_now();
        }

        drop(manager);
        assert_eq!(completed.load(Ordering::SeqCst), 500);
    }

    /// Concurrent `add` calls from multiple OS threads populate separate shards
    /// and are all cancelled on `Manager::drop`.
    #[test]
    fn concurrent_add_across_threads() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let manager = Arc::new(Manager::new());

        let threads: Vec<_> = (0..4)
            .map(|_| {
                let manager = manager.clone();
                let dropped = dropped.clone();
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        let counter = dropped.clone();
                        manager.add(move || {
                            struct Guard(Arc<AtomicUsize>);
                            impl Drop for Guard {
                                fn drop(&mut self) {
                                    self.0.fetch_add(1, Ordering::SeqCst);
                                }
                            }
                            let _guard = Guard(counter);
                            loop {
                                coroutine::sleep(Duration::from_millis(1));
                            }
                        });
                    }
                })
            })
            .collect();

        for t in threads {
            t.join().unwrap();
        }

        drop(manager);
        assert_eq!(dropped.load(Ordering::SeqCst), 200);
    }

    #[test]
    fn add_unsafe_borrows_stack_data() {
        let local = AtomicUsize::new(0);
        let manager = Manager::new();

        for _ in 0..20 {
            unsafe {
                manager.add_unsafe(|| {
                    local.fetch_add(1, Ordering::SeqCst);
                    loop {
                        coroutine::sleep(Duration::from_millis(1));
                    }
                });
            }
        }

        drop(manager);
        assert_eq!(local.load(Ordering::SeqCst), 20);
    }
}

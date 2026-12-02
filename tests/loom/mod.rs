#![allow(dead_code, unused_imports)]

#[cfg(all(loom, not(debug_assertions)))]
compile_error!("loom tests requires debug_assertions enabled");

#[cfg(not(loom))]
pub use std::sync::Arc;
#[cfg(all(not(loom), not(feature = "domain-gc")))]
pub use std::thread;
#[cfg(not(loom))]
pub use std::{cell::Cell, sync::atomic::fence};

use hazarc::{
    arc::ArcPtr,
    atomic::AtomicArcPtr,
    domain::{Domain, DomainExt},
};
// TODO
// The loom `Arc` detects the leaks, unlike `std::sync::Arc`
#[cfg(loom)]
pub use loom::{cell::Cell, sync::atomic::fence, sync::Arc};

// TODO
/// Domain usable with [`model`], whose writes depend on the reclamation.
pub trait ModelDomain: Domain {
    // TODO
    /// [`AtomicArcPtr::store`], followed by a reclamation with deferred reclamation, so the
    /// retired Arc is reclaimed while the other threads run.
    fn store<A: ArcPtr>(atomic_arc: &AtomicArcPtr<A, Self>, arc: A);

    /// [`AtomicArcPtr::swap_static`], only with deferred reclamation.
    fn store_and_retire<A: ArcPtr + Send + Sync + 'static>(
        atomic_arc: std::sync::Arc<AtomicArcPtr<A, Self>>,
        arc: A,
    );

    // TODO
    /// `DomainExt::reclaim` with deferred reclamation, 0 with immediate reclamation, which never
    /// retires.
    fn reclaim() -> usize;

    // TODO
    /// `DomainExt::has_retired` with deferred reclamation, `false` with immediate reclamation.
    fn has_retired() -> bool;
}

// TODO
/// Wraps `loom::model`, releasing the main thread's node of domain `D` at the end of each
/// iteration: loom drops lazy statics before main thread-locals, so a node acquired by a load in
/// the main thread must be released first. The retired Arcs are reclaimed at the end of each
/// iteration.
///
/// Loom doesn't support `SeqCst` operations, so domains without asymmetric barriers, which rely
/// on them, are skipped.
pub fn model<D: ModelDomain>(f: impl Fn() + Sync + Send + 'static) {
    #[cfg(not(loom))]
    {
        #[cfg(feature = "domain-gc")]
        thread::RELEASE_NODE.with(|release| release.set(Some(D::release_thread_local_node)));
        f();
        D::reclaim();
        assert!(!D::has_retired(), "retired Arcs still borrowed");
    }
    #[cfg(loom)]
    if std::any::TypeId::of::<D::Synchronization>()
        != std::any::TypeId::of::<hazarc::domain::Sequential>()
    {
        thread::RELEASE_NODE.with(|release| release.set(Some(D::release_thread_local_node)));
        loom::model(move || {
            f();
            D::release_thread_local_node();
            D::reclaim();
            assert!(!D::has_retired(), "retired Arcs still borrowed");
            // TODO
            // Loom resets its lazy statics, hence the static list, at each iteration: its nodes
            // are deallocated, so the memory doesn't grow with the iterations.
            // SAFETY: the nodes of the model's threads are released, and nothing is reclaiming
            unsafe { D::static_list().deallocate() };
        });
    }
}

// TODO
/// Delays the deallocations, so addresses are not reused within a loom iteration: the allocator
/// state is not reset between iterations, so address reuse, e.g. a new Arc allocated at the
/// address of a dropped one, would make the model non-deterministic. Never freeing memory saturates
/// it, so only the last [`DELAYED`] deallocations are delayed, the window being assumed larger than
/// the deallocations of an iteration (including the ones of the tests running concurrently).
#[cfg(loom)]
const _: () = {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        collections::VecDeque,
        sync::Mutex,
    };

    // TODO
    /// The number of delayed deallocations.
    const DELAYED: usize = 10000;

    struct DelayingAllocator(Mutex<VecDeque<(usize, Layout)>>);

    unsafe impl GlobalAlloc for DelayingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            let mut pending = self.0.lock().unwrap_or_else(|err| err.into_inner());
            // TODO
            // Allocated once with its full capacity, so the queue never reallocates, which would
            // deallocate reentrantly with the lock held
            if pending.capacity() == 0 {
                pending.reserve_exact(DELAYED);
            }
            if pending.len() == DELAYED {
                let (ptr, layout) = pending.pop_front().unwrap();
                unsafe { System.dealloc(ptr as *mut u8, layout) };
            }
            // TODO
            // `usize`, as a pointer isn't `Send`, so the static `Mutex` wouldn't be `Sync`
            pending.push_back((ptr as usize, layout));
        }
    }

    #[global_allocator]
    static ALLOCATOR: DelayingAllocator = DelayingAllocator(Mutex::new(VecDeque::new()));
};

// TODO
/// `std::thread` with a `scope` whose spawned threads release the node of the model's domain at
/// the end of their main function: `std::thread::scope` doesn't wait for the thread-local
/// destructors, which release the nodes otherwise, so with `domain-gc`, the last one would run its
/// reclamation concurrently with the final one of `model`, which would skip the rings it holds.
#[cfg(all(not(loom), feature = "domain-gc"))]
pub mod thread {
    use std::cell::Cell;
    pub use std::thread::*;

    thread_local! {
        // TODO
        /// The node release of the model's domain, set by `model` in the test's thread.
        pub static RELEASE_NODE: Cell<Option<fn()>> = const { Cell::new(None) };
    }

    pub struct Scope<'scope, 'env> {
        scope: &'scope std::thread::Scope<'scope, 'env>,
        release_node: Option<fn()>,
    }

    impl<'scope> Scope<'scope, '_> {
        pub fn spawn<T: Send + 'scope>(
            &self,
            f: impl FnOnce() -> T + Send + 'scope,
        ) -> ScopedJoinHandle<'scope, T> {
            let release_node = self.release_node;
            self.scope.spawn(move || {
                let result = f();
                if let Some(release_node) = release_node {
                    release_node();
                }
                result
            })
        }
    }

    pub fn scope<'env, T>(f: impl for<'scope> FnOnce(&Scope<'scope, 'env>) -> T) -> T {
        let release_node = RELEASE_NODE.with(Cell::get);
        std::thread::scope(|scope| {
            f(&Scope {
                scope,
                release_node,
            })
        })
    }
}

#[cfg(loom)]
pub mod thread {
    use std::{
        cell::RefCell,
        marker::PhantomData,
        panic::{catch_unwind, AssertUnwindSafe},
    };

    use loom::thread::JoinHandle;
    pub use loom::thread::{spawn, yield_now};

    std::thread_local! {
        // TODO
        /// The node release of the model's domain, set by `model` in the test's OS thread, which
        /// runs all the loom threads: a spawned thread releases its node before publishing its
        /// result, as loom drops its thread-locals after, so the release would not happen before
        /// the join, and `deallocate` at the end of the model could observe the node in use.
        pub static RELEASE_NODE: std::cell::Cell<Option<fn()>> = const { std::cell::Cell::new(None) };
    }

    /// Type-erased thread result.
    trait ThreadResult {}
    impl<T> ThreadResult for T {}

    /// Thread result with its lifetime erased; it never outlives the scope, as all threads are
    /// joined, and their results dropped, before the end of the scope.
    type ErasedResult = std::thread::Result<Box<dyn ThreadResult + Send + 'static>>;

    #[derive(Default)]
    pub struct Scope<'env> {
        handles: RefCell<Vec<Option<JoinHandle<ErasedResult>>>>,
        dummy: loom::sync::Arc<loom::sync::atomic::AtomicUsize>,
        _env: PhantomData<&'env mut ()>,
    }

    impl Drop for Scope<'_> {
        fn drop(&mut self) {
            // Like `std::thread::scope`, results that were not taken are dropped after the join.
            for handle in self.handles.get_mut().drain(..).flatten() {
                if let Err(err) = handle.join().unwrap() {
                    std::panic::resume_unwind(err);
                }
            }
        }
    }

    impl<'env> Scope<'env> {
        pub fn spawn<T: Send + 'env>(
            &self,
            f: impl FnOnce() -> T + Send + 'env,
        ) -> ScopedJoinHandle<'_, 'env, T> {
            let mut handles = self.handles.borrow_mut();
            let handle_idx = handles.len();
            let dummy = self.dummy.clone();
            handles.push(Some(spawn(unsafe {
                core::mem::transmute::<
                    Box<dyn FnOnce() -> ErasedResult + Send + 'env>,
                    Box<dyn FnOnce() -> ErasedResult + Send + 'static>,
                >(Box::new(move || {
                    // https://github.com/tokio-rs/loom/issues/392
                    dummy.store(1, loom::sync::atomic::Ordering::Relaxed);
                    // https://github.com/tokio-rs/loom/issues/417
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        core::mem::transmute::<
                            Box<dyn ThreadResult + Send + 'env>,
                            Box<dyn ThreadResult + Send + 'static>,
                        >(Box::new(f()))
                    }));
                    if let Some(release_node) = RELEASE_NODE.with(std::cell::Cell::get) {
                        release_node();
                    }
                    result
                }))
            })));
            ScopedJoinHandle {
                scope: self,
                handle_idx,
                _result: PhantomData,
            }
        }
    }

    pub struct ScopedJoinHandle<'scope, 'env, T> {
        scope: &'scope Scope<'env>,
        handle_idx: usize,
        _result: PhantomData<T>,
    }

    impl<T> ScopedJoinHandle<'_, '_, T> {
        pub fn join(self) -> std::thread::Result<T> {
            let handle = self.scope.handles.borrow_mut()[self.handle_idx].take();
            let result = handle.unwrap().join().unwrap()?;
            // SAFETY: the result has been boxed from a `T` by the spawned thread
            Ok(*unsafe { Box::from_raw(Box::into_raw(result) as *mut T) })
        }
    }

    pub fn scope<'env, T>(f: impl FnOnce(&Scope<'env>) -> T) -> T {
        let scope = Scope::default();
        scope.dummy.store(1, loom::sync::atomic::Ordering::Relaxed);
        f(&scope)
    }
}

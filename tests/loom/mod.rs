#![allow(dead_code, unused_imports)]

#[cfg(all(loom, not(debug_assertions)))]
compile_error!("loom tests requires debug_assertions enabled");

#[cfg(not(loom))]
pub use std::sync::Arc;
#[cfg(not(loom))]
pub use std::thread;
#[cfg(not(loom))]
pub use std::{cell::Cell, sync::atomic::fence};

use hazarc::{
    arc::ArcPtr,
    atomic::AtomicArcPtr,
    domain::{Domain, DomainExt, DomainNodeRef},
};
// TODO
// The loom `Arc` detects the leaks, unlike `std::sync::Arc`
#[cfg(loom)]
pub use loom::{cell::Cell, sync::atomic::fence, sync::Arc};

// TODO
/// Domain usable with [`model`], whose writes depend on the reclamation.
pub trait ModelDomain: Domain {
    /// [`AtomicArcPtr::swap_static`], only with deferred reclamation.
    fn store_static<A: ArcPtr + Send + Sync + 'static>(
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

std::thread_local! {
    // TODO
    /// Whether [`model`] reserves a node for each of the first [`thread::RESERVED_NODE_COUNT`]
    /// threads spawned in an iteration, set at their start and unset at their end: the
    /// acquisitions and releases of nodes multiply the interleavings explored by loom. A test
    /// relying on them, e.g. on a node reused by another thread, sets it to `false` before
    /// calling [`model`]. Only used by loom.
    pub static USE_RESERVED_NODES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

// TODO
/// Wraps `loom::model`, releasing the main thread's node of domain `D` at the end of each
/// iteration: loom drops lazy statics before main thread-locals, so a node acquired by a load in
/// the main thread must be released first. The retired Arcs are reclaimed at the end of each
/// iteration.
///
/// Loom doesn't support `SeqCst` operations, so domains without asymmetric barriers, which rely
/// on them, are skipped.
///
/// See [`USE_RESERVED_NODES`].
pub fn model<D: ModelDomain>(f: impl Fn() + Sync + Send + 'static) {
    #[cfg(not(loom))]
    {
        f();
        // TODO
        // Until nothing is reclaimed, as the drops may retire, e.g. the drop of an `AtomicArc`
        // whose last reference is held by a retired Arc (`retire_static`)
        while D::reclaim() > 0 {}
        assert!(!D::has_retired(), "retired Arcs still borrowed");
    }
    #[cfg(loom)]
    if std::any::TypeId::of::<D::Synchronization>()
        != std::any::TypeId::of::<hazarc::domain::Sequential>()
    {
        let use_reserved_nodes = USE_RESERVED_NODES.with(std::cell::Cell::get);
        let _delaying = delayed_dealloc::Delaying::start();
        loom::model(move || {
            thread::THREAD_NODES.with(|nodes| {
                nodes.set(Some(thread::ThreadNodes {
                    set_reserved_node: set_reserved_node::<D>,
                    unset_node: unset_node::<D>,
                    reserved: if use_reserved_nodes {
                        std::array::from_fn(|_| D::static_list().acquire_node().into_raw().as_ptr())
                    } else {
                        [std::ptr::null_mut(); _]
                    },
                }));
            });
            f();
            D::release_thread_local_node();
            // TODO
            // The reserved nodes not released by their thread, see `thread::Scope::spawn`
            let nodes = thread::THREAD_NODES.with(std::cell::Cell::take).unwrap();
            for node in (nodes.reserved.into_iter()).filter_map(std::ptr::NonNull::new) {
                // SAFETY: acquired above, no longer used by its thread, and not released
                unsafe { D::static_list().release_node(DomainNodeRef::from_raw(node)) };
            }
            // TODO
            // See above
            while D::reclaim() > 0 {}
            assert!(!D::has_retired(), "retired Arcs still borrowed");
            // TODO
            // Loom resets its lazy statics, hence the static list, at each iteration: its nodes
            // are deallocated, so the memory doesn't grow with the iterations.
            // SAFETY: the nodes of the model's threads are released, and nothing is reclaiming
            unsafe { D::static_list().deallocate() };
            delayed_dealloc::flush();
        });
    }
}

// TODO
/// Sets the reserved node as the thread-local node of the current thread.
///
/// # Safety
///
/// `index` must be the one of the current thread, see [`thread::Scope::spawn`].
#[cfg(loom)]
unsafe fn set_reserved_node<D: Domain>(index: usize) {
    if let Some(node) = thread::reserved_node(index) {
        // SAFETY: the node is acquired by `model`, not released, and reserved for this thread
        unsafe { D::set_thread_local_node(Some(DomainNodeRef::from_raw(node))) };
    }
}

// TODO
/// Unsets the reserved node of the current thread, if it is still its thread-local node;
/// otherwise, the thread-local node, if any, is released, and a reserved node, released by the
/// thread, e.g. by the generation wrap of a load (see `hazarc_test_generation_wrap`), is marked so
/// that `model` doesn't release it again.
#[cfg(loom)]
fn unset_node<D: Domain>(index: usize) {
    let reserved = thread::reserved_node(index);
    match D::get_thread_local_node() {
        Some(current) if Some(current.into_raw()) == reserved => {
            // SAFETY: unsetting the node is always safe
            unsafe { D::set_thread_local_node(None) };
        }
        _ => {
            D::release_thread_local_node();
            if reserved.is_some() {
                thread::THREAD_NODES.with(|cell| {
                    let mut nodes = cell.get().unwrap();
                    nodes.reserved[index] = std::ptr::null_mut();
                    cell.set(Some(nodes));
                });
            }
        }
    }
}

// TODO
/// Delays the deallocations of the model's thread until the end of each loom iteration, so
/// addresses are not reused within an iteration: the allocator state is not reset between
/// iterations, so address reuse, e.g. a new Arc allocated at the address of a dropped one, would
/// make the model non-deterministic. Loom runs all the threads of a model on the OS thread of the
/// test, so the delayed deallocations are thread-local, without synchronization. Outside of
/// [`model`], e.g. in the threads of the test harness, deallocations are not delayed.
#[cfg(loom)]
mod delayed_dealloc {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::UnsafeCell,
        mem::{self, ManuallyDrop},
    };

    // TODO
    /// The maximal number of deallocations delayed in an iteration; exceeding it aborts, as the
    /// vector can't be reallocated in the allocator.
    const CAPACITY: usize = 10000;

    type Pending = Vec<(*mut u8, Layout)>;

    std::thread_local! {
        // TODO
        /// The delayed deallocations, delaying only with a non-null capacity. `ManuallyDrop`, so
        /// no thread-local destructor is registered at the first access, which could allocate and
        /// deallocate reentrantly; its buffer is deallocated by [`Delaying`].
        static PENDING: UnsafeCell<ManuallyDrop<Pending>> =
            const { UnsafeCell::new(ManuallyDrop::new(Vec::new())) };
    }

    fn with_pending<R>(f: impl FnOnce(&mut Pending) -> R) -> R {
        // SAFETY: never reentrant: the closures only call `System`, which never calls the global
        // allocator, or allocate (not deallocate) through it
        PENDING.with(|pending| f(unsafe { &mut *pending.get() }))
    }

    // TODO
    /// Deallocates the delayed deallocations, at the end of a loom iteration.
    pub fn flush() {
        with_pending(|pending| {
            while let Some((ptr, layout)) = pending.pop() {
                // SAFETY: allocated by `System`, and deallocated through the global allocator
                unsafe { System.dealloc(ptr, layout) };
            }
        });
    }

    // TODO
    /// Delays the deallocations of the thread until dropped, also on unwind.
    pub struct Delaying(());

    impl Delaying {
        pub fn start() -> Self {
            // TODO
            // Allocated before borrowing the vector: the allocation doesn't touch it, but stays
            // out of the borrow anyway
            let vec = Vec::with_capacity(CAPACITY);
            with_pending(|pending| {
                assert_eq!(pending.capacity(), 0, "nested delayed deallocations");
                *pending = vec;
            });
            Self(())
        }
    }

    impl Drop for Delaying {
        fn drop(&mut self) {
            flush();
            let vec = ManuallyDrop::new(with_pending(mem::take));
            let layout = Layout::array::<(*mut u8, Layout)>(vec.capacity()).unwrap();
            // TODO
            // Deallocated with `System`, as a drop would delay the deallocation of the buffer
            // into itself
            // SAFETY: the buffer is allocated with this layout by the global allocator, i.e. by
            // `System`, and no longer used
            unsafe { System.dealloc(vec.as_ptr() as *mut u8, layout) };
        }
    }

    struct DelayingAllocator;

    unsafe impl GlobalAlloc for DelayingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            let delayed = with_pending(|pending| {
                if pending.capacity() == 0 {
                    return false;
                }
                if pending.len() == pending.capacity() {
                    // TODO
                    // Unwinding from the allocator is undefined behavior
                    eprintln!("more than {CAPACITY} delayed deallocations in a loom iteration");
                    std::process::abort();
                }
                pending.push((ptr, layout));
                true
            });
            if !delayed {
                unsafe { System.dealloc(ptr, layout) };
            }
        }
    }

    #[global_allocator]
    static ALLOCATOR: DelayingAllocator = DelayingAllocator;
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

    // TODO
    /// The number of reserved nodes, see [`super::USE_RESERVED_NODES`]: the tests spawn at most 3
    /// threads.
    pub const RESERVED_NODE_COUNT: usize = 3;

    // TODO
    /// The node operations of the model's domain, and the nodes reserved for the threads of the
    /// iteration (null if not reserved, or released by their thread), see [`Scope::spawn`].
    #[derive(Clone, Copy)]
    pub struct ThreadNodes {
        pub set_reserved_node: unsafe fn(usize),
        pub unset_node: fn(usize),
        pub reserved: [*mut (); RESERVED_NODE_COUNT],
    }

    std::thread_local! {
        // TODO
        /// Set by `model` at the start of each iteration, in the test's OS thread, which runs all
        /// the loom threads.
        pub static THREAD_NODES: std::cell::Cell<Option<ThreadNodes>> =
            const { std::cell::Cell::new(None) };
    }

    // TODO
    /// The node reserved for the thread of the index, if any.
    pub fn reserved_node(index: usize) -> Option<std::ptr::NonNull<()>> {
        let nodes = THREAD_NODES.with(std::cell::Cell::get).unwrap();
        std::ptr::NonNull::new(*nodes.reserved.get(index)?)
    }

    /// Type-erased thread result.
    trait ThreadResult {}
    impl<T> ThreadResult for T {}

    /// Thread result with its lifetime erased; it never outlives the scope, as all threads are
    /// joined, and their results dropped, before the end of the scope.
    type ErasedResult = std::thread::Result<Box<dyn ThreadResult + Send + 'static>>;

    // TODO
    /// The handles of the spawned threads, joined when dropped.
    #[derive(Default)]
    struct Handles(RefCell<Vec<Option<JoinHandle<ErasedResult>>>>);

    impl Drop for Handles {
        fn drop(&mut self) {
            // Like `std::thread::scope`, results that were not taken are dropped after the join.
            for handle in self.0.get_mut().drain(..).flatten() {
                if let Err(err) = handle.join().unwrap() {
                    std::panic::resume_unwind(err);
                }
            }
        }
    }

    // TODO
    // Same lifetimes as `std::thread::Scope`; the joining drop is on `Handles`, as a `Drop` on a
    // type borrowed for its own `'scope` would be rejected by the drop check.
    #[derive(Default)]
    pub struct Scope<'scope, 'env: 'scope> {
        handles: Handles,
        dummy: loom::sync::Arc<loom::sync::atomic::AtomicUsize>,
        _scope: PhantomData<&'scope mut &'scope ()>,
        _env: PhantomData<&'env mut &'env ()>,
    }

    impl<'scope> Scope<'scope, '_> {
        pub fn spawn<T: Send + 'scope>(
            &'scope self,
            f: impl FnOnce() -> T + Send + 'scope,
        ) -> ScopedJoinHandle<'scope, T> {
            let mut handles = self.handles.0.borrow_mut();
            let handle_idx = handles.len();
            let dummy = self.dummy.clone();
            handles.push(Some(spawn(unsafe {
                core::mem::transmute::<
                    Box<dyn FnOnce() -> ErasedResult + Send + 'scope>,
                    Box<dyn FnOnce() -> ErasedResult + Send + 'static>,
                >(Box::new(move || {
                    // https://github.com/tokio-rs/loom/issues/392
                    dummy.store(1, loom::sync::atomic::Ordering::Relaxed);
                    let nodes = THREAD_NODES.with(std::cell::Cell::get).unwrap();
                    // SAFETY: the index of this thread
                    (nodes.set_reserved_node)(handle_idx);
                    // https://github.com/tokio-rs/loom/issues/417
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        core::mem::transmute::<
                            Box<dyn ThreadResult + Send + 'scope>,
                            Box<dyn ThreadResult + Send + 'static>,
                        >(Box::new(f()))
                    }));
                    // TODO
                    // The thread-local node is unset (if reserved) or released before publishing
                    // the result, as loom drops the thread-locals after, so the release would not
                    // happen before the join, and `deallocate` at the end of the model could
                    // observe the node in use.
                    (nodes.unset_node)(handle_idx);
                    result
                }))
            })));
            ScopedJoinHandle {
                handles: &self.handles,
                handle_idx,
                _result: PhantomData,
            }
        }
    }

    pub struct ScopedJoinHandle<'scope, T> {
        handles: &'scope Handles,
        handle_idx: usize,
        _result: PhantomData<T>,
    }

    impl<T> ScopedJoinHandle<'_, T> {
        pub fn join(self) -> std::thread::Result<T> {
            let handle = self.handles.0.borrow_mut()[self.handle_idx].take();
            let result = handle.unwrap().join().unwrap()?;
            // SAFETY: the result has been boxed from a `T` by the spawned thread
            Ok(*unsafe { Box::from_raw(Box::into_raw(result) as *mut T) })
        }
    }

    pub fn scope<'env, T>(f: impl for<'scope> FnOnce(&'scope Scope<'scope, 'env>) -> T) -> T {
        let scope = Scope::default();
        scope.dummy.store(1, loom::sync::atomic::Ordering::Relaxed);
        f(&scope)
    }
}

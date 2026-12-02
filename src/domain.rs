//! Globally allocated helper for the `AtomicArc` algorithm.
//!
//! A domain maintains a global list [`DomainList`] of per-thread nodes. Each thread participating
//! in the domain usually caches a node reference [`DomainNodeRef`] into a thread-local storage.
//! The [`Domain`] trait gives an interface to access the domain's list and nodes.
//!
//! Each domain's node owns a number of borrow slots, which allows
//! [`AtomicArc::load`](crate::AtomicArc::load) to "borrow" an Arc reference without having to
//! increment its reference count. If all slots are in use, `AtomicArc::load` falls back to cloning
//! the Arc, so it is not limited by the number of slots.
//!
//! Domains are isolated from each other, removing contention between `AtomicArc` using different
//! domains.
//!
//! A `Domain` also specifies the parameters of the algorithm used by all the `AtomicArc`s in the
//! domain, allowing different algorithm variants to be used for different use cases.
//!
//! The name "domain" comes from hazard pointer's domain terminology from which it is inspired.
//!
//! # Examples
//!
//! Domains are usually declared using the [`domain`](crate::domain!) macro.
//!
//! ```rust
//! # use hazarc::AtomicArc;
//! hazarc::domain!(MyDomain);
//!
//! type MyAtomicArc<T> = AtomicArc<T, MyDomain>;
//! ```
//!
//! # Static memory allocation
//!
//! Nodes allocated in a domain are never freed, and are reused as much as possible if their
//! associated thread is terminated. Rust doesn't provide destructors for static data, so the nodes
//! will be reported as "still reachable" by tools like Valgrind. It should not be considered as a
//! memory leak, as the number of threads is normally bounded, and the memory allocations are indeed
//! still reachable.
//!
//! However, if memory reclamation matters, an experimental `domain-gc` feature can be enabled to
//! provide automatic domain deallocation, at the cost of some overhead in reclamation. The
//! deallocation is best-effort; it should happen in normal cases but some non-trivial concurrent
//! workflows can theoretically prevent it.
//!
//! With a deferred reclamation, each node also holds a ring of the Arcs retired by its thread,
//! which are dropped by their reclamation, or by the list's deallocation.

use alloc::alloc::{alloc_zeroed, dealloc, handle_alloc_error};
use core::{
    alloc::Layout,
    borrow::Borrow,
    cell::{Cell, UnsafeCell},
    iter,
    marker::PhantomData,
    ops::Deref,
    ptr::NonNull,
};

use crossbeam_utils::CachePadded;

#[allow(unused_imports)]
use crate::msrv::{prelude::*, OffsetFromUnsigned, StrictProvenance};
use crate::{
    arc::ArcPtr,
    atomic::AtomicArcPtr,
    loom::sync::atomic::{
        AtomicBool, AtomicPtr, AtomicUsize,
        Ordering::{Acquire, Relaxed, Release, SeqCst},
    },
    msrv::{
        fmt, hint,
        ptr::{self, addr_of_mut},
    },
    reclamation::{RetiredList, RetiredRing, RetiredRingHeader, Swapped, ACQUIRED, NON_EMPTY},
    utils::{abort_before_overflow, defer, TaggedPtr, NULL},
};

/// Default number of borrow slots of [`domain!`](crate::domain!) and `pthread_domain!` macros.
pub const DEFAULT_BORROW_SLOT_COUNT: usize = 32;

#[cfg(feature = "domain-gc")]
const GC_FLAG: usize = 1;
const IN_USE: usize = 1;

macro_rules! node_field {
    ($node:ident.$field:ident) => {
        unsafe { &(*$node.node.as_ptr()).$field }
    };
}

macro_rules! node_field_getter {
    ($field:ident: $ty:ty) => {
        #[inline(always)]
        pub(crate) fn $field(&self) -> &'static $ty {
            node_field!(self.$field)
        }
    };
}

/// Accessors for the domain's static list and thread-local nodes, and parameters of the
/// `AtomicArc` algorithm.
///
/// The trait is usually implemented using the [`domain`](crate::domain!) macro, whose optional
/// parameters set them.
///
/// [`DomainExt`] methods can be used to handle domain's node lifecycle, and reclaim the retired
/// Arcs.
///
/// See [`module`](self) documentation.
///
/// # Safety
///
/// - [`static_list`](Self::static_list) must return a single static list.
/// - [`get_thread_local_node`](Self::get_thread_local_node) must return the node set with
///   [`set_thread_local_node`](Self::set_thread_local_node).
pub unsafe trait Domain: Sized + Send + Sync + 'static {
    /// Number of borrow slots of a thread-local node.
    const BORROW_SLOT_COUNT: usize;
    /// Synchronization of `AtomicArc` operations: [`Sequential`] for sequentially consistent
    /// operations, or an [`AsymmetricBarriers`] implementation.
    ///
    /// See crate [documentation](crate#synchronization-and-memory-ordering).
    type Synchronization: Synchronization;
    /// Whether the reclamation of the Arcs swapped out of `AtomicArc` is [`Immediate`], or deferred
    /// with a [`DeferredReclamation`] implementation.
    ///
    /// See crate [documentation](crate#reclamation).
    type Reclamation: Reclamation;
    /// Returns the domain's static list.
    fn static_list() -> &'static DomainList<Self>;
    /// Returns the domain's thread-local node.
    fn get_thread_local_node() -> Option<DomainNodeRef<Self>>;
    /// Sets the domain's thread-local node.
    ///
    /// # Safety
    ///
    /// If not `None`, the node must have been acquired from the domain's static list,
    /// and must not have been released.
    unsafe fn set_thread_local_node(node: Option<DomainNodeRef<Self>>);
}

/// [`Domain`] utility methods to handle domain's node lifecycle and retired Arcs reclamation.
pub trait DomainExt: Domain {
    // TODO
    /// The Arc swapped out of an `AtomicArc` of the domain, see [`Reclamation::Swapped`].
    type Swapped<A: ArcPtr>: Borrow<A>;
    // TODO
    /// See [`Reclamation::swap_result`].
    ///
    /// # Safety
    ///
    /// See [`Reclamation::swap_result`].
    #[doc(hidden)]
    unsafe fn swap_result<A: ArcPtr>(
        atomic_arc: &AtomicArcPtr<A, Self>,
        prev_ptr: *mut (),
        new_ptr: *mut (),
    ) -> Self::Swapped<A>;
    /// Gets the domain's thread-local node, or acquires one from the static list and caches it.
    fn get_or_acquire_thread_local_node() -> DomainNodeRef<Self> {
        #[cold]
        #[inline(never)]
        fn acquire_node<D: Domain>() -> DomainNodeRef<D> {
            let node = D::static_list().acquire_node();
            unsafe { D::set_thread_local_node(Some(node)) };
            node
        }
        Self::get_thread_local_node().unwrap_or_else(acquire_node::<Self>)
    }
    /// Releases the domain's thread-local node, if there is one stored.
    fn release_thread_local_node() {
        if let Some(node) = Self::get_thread_local_node() {
            unsafe { Self::set_thread_local_node(None) };
            unsafe { Self::static_list().release_node(node) };
        }
    }
    /// Attempts to reclaim the retired Arcs of the domain.
    ///
    /// See [`DomainList::reclaim`].
    fn reclaim() -> ReclamationResult
    where
        Self::Reclamation: DeferredReclamation,
    {
        Self::static_list().reclaim()
    }
    /// Returns whether the domain has some retired Arcs to be reclaimed.
    ///
    /// See [`DomainList::has_retired`].
    fn has_retired() -> bool
    where
        Self::Reclamation: DeferredReclamation,
    {
        Self::static_list().has_retired()
    }
    // TODO
    /// Returns the reclamation instance of the domain.
    ///
    /// See [`DomainList::reclamation`].
    fn reclamation() -> &'static Self::Reclamation
    where
        Self::Reclamation: DeferredReclamation,
    {
        Self::static_list().reclamation()
    }
}

impl<D: Domain> DomainExt for D {
    type Swapped<A: ArcPtr> = <D::Reclamation as Reclamation>::Swapped<A, D>;
    #[inline(always)]
    unsafe fn swap_result<A: ArcPtr>(
        atomic_arc: &AtomicArcPtr<A, Self>,
        prev_ptr: *mut (),
        new_ptr: *mut (),
    ) -> Self::Swapped<A> {
        // SAFETY: same function contract
        unsafe { D::Reclamation::swap_result(atomic_arc, prev_ptr, new_ptr) }
    }
}

pub(crate) trait PrivateDomainExt: Domain {
    const ASYMMETRIC_BARRIERS: bool =
        <Self::Synchronization as private::Synchronization>::ASYMMETRIC_BARRIERS;
    #[inline(always)]
    fn init_barriers() {
        <Self::Synchronization as private::Synchronization>::init_barriers();
    }
    #[inline(always)]
    fn light_barrier() {
        <Self::Synchronization as private::Synchronization>::light_barrier();
    }
    #[inline(always)]
    fn heavy_barrier() {
        <Self::Synchronization as private::Synchronization>::heavy_barrier();
    }
    const DEFERRED: bool = <Self::Reclamation as private::Reclamation>::DEFERRED;
    const IMMEDIATE: bool = !Self::DEFERRED;
    const LOADING_GENERATION: bool =
        <Self::Reclamation as private::Reclamation>::LOADING_GENERATION;
    /// Whether slots have a releasing flag, see [`SlotRef::releasing`].
    const RELEASING_FLAG: bool = Self::ASYMMETRIC_BARRIERS && Self::IMMEDIATE;
}

impl<D: Domain> PrivateDomainExt for D {}

// TODO
/// The synchronization of `AtomicArc` operations: [`Sequential`], or an [`AsymmetricBarriers`]
/// implementation.
///
/// See crate [documentation](crate#synchronization-and-memory-ordering).
pub trait Synchronization: private::Synchronization {}

impl Synchronization for Sequential {}

impl<B: AsymmetricBarriers> Synchronization for B {}

/// All [`AtomicArc`](crate::AtomicArc) operations are `SeqCst`.
#[derive(Debug)]
pub struct Sequential;

/// Asymmetric memory barriers.
///
/// # Safety
///
/// A light barrier and a heavy barrier must synchronize like two `fence(SeqCst)`.
pub unsafe trait AsymmetricBarriers: 'static {
    /// Initializes the barriers' implementation. This helper should eventually be called, but
    /// `light_barrier` must not rely on it. Instead, the initialization should also be done in
    /// `heavy_barrier`, with `light_barrier` falling back to `fence(SeqCst)` in the meantime.
    #[inline(always)]
    fn init() {}
    /// Barrier executed in the critical path of loads, e.g. a compiler fence.
    fn light_barrier();
    /// Barrier executed in reclamations, e.g. a process-wide memory barrier like Linux
    /// `membarrier`.
    fn heavy_barrier();
}

#[cfg(feature = "thread-executor")]
pub use crate::executor::ThreadExecutor;
#[cfg(feature = "tokio-executor")]
pub use crate::executor::TokioExecutor;
#[cfg(feature = "membarrier")]
pub use crate::membarrier::Membarrier;
pub use crate::{
    executor::{DelegatedReclamation, ReclamationLoop},
    reclamation::ReclamationResult,
    threshold_reclamation::ThresholdReclamation,
};

// TODO
/// The reclamation of the Arcs swapped out of `AtomicArc`s: [`Immediate`], or a
/// [`DeferredReclamation`] implementation.
///
/// See crate [documentation](crate#reclamation).
pub trait Reclamation: private::Reclamation {
    // TODO
    /// The Arc swapped out of an `AtomicArc` by its writes, e.g. [`AtomicArcPtr::swap`]: the Arc
    /// itself with [`Immediate`], or a [`Swapped`] retiring it when dropped with a
    /// [`DeferredReclamation`].
    type Swapped<A: ArcPtr, D: Domain<Reclamation = Self>>: Borrow<A>;
    // TODO
    /// Reclaims (with [`Immediate`]) the Arc swapped out of the `AtomicArc`, or wraps it into a
    /// [`Swapped`] retiring it detached.
    ///
    /// # Safety
    ///
    /// `prev_ptr` must have been swapped out of the `AtomicArc` for `new_ptr`.
    #[doc(hidden)]
    unsafe fn swap_result<A: ArcPtr, D: Domain<Reclamation = Self>>(
        atomic_arc: &AtomicArcPtr<A, D>,
        prev_ptr: *mut (),
        new_ptr: *mut (),
    ) -> Self::Swapped<A, D>;
}

impl<const SERIALIZED: bool> Reclamation for Immediate<SERIALIZED> {
    type Swapped<A: ArcPtr, D: Domain<Reclamation = Self>> = A;
    #[inline(always)]
    unsafe fn swap_result<A: ArcPtr, D: Domain<Reclamation = Self>>(
        atomic_arc: &AtomicArcPtr<A, D>,
        prev_ptr: *mut (),
        new_ptr: *mut (),
    ) -> A {
        // SAFETY: same function contract
        unsafe { atomic_arc.reclaim(prev_ptr, new_ptr) }
    }
}

impl<R: DeferredReclamation> Reclamation for R {
    type Swapped<A: ArcPtr, D: Domain<Reclamation = Self>> = Swapped<A, D>;
    #[inline(always)]
    unsafe fn swap_result<A: ArcPtr, D: Domain<Reclamation = Self>>(
        atomic_arc: &AtomicArcPtr<A, D>,
        prev_ptr: *mut (),
        new_ptr: *mut (),
    ) -> Swapped<A, D> {
        // SAFETY: same function contract, with a deferred reclamation
        unsafe { Swapped::new(atomic_arc, prev_ptr, new_ptr) }
    }
}

/// The reclamation of a swapped-out Arc is immediate and wait-free.
///
/// Arc's borrows are upgraded to an Arc clone by the reclamation, which costs an additional
/// synchronization in the borrows' release.
///
/// Each write scans the domain, so with [`AsymmetricBarriers`], it executes a heavy barrier, which
/// slows down the whole program: this combination is a niche, for rare and controlled writes, where
/// the previous Arc must be freed by the write itself (no retired Arc, no reclamation thread), or
/// for non-`'static` Arcs; otherwise, prefer a [`DeferredReclamation`].
// TODO
/// `SERIALIZED` assumes that the writes of each `AtomicArc` of the domain are serialized — with a
/// mutex, a MPSC task, etc. As each write helps the pending loads of its `AtomicArc`, serialized
/// writes save a small overhead in the non-critical path of reads, and a larger one in writes on
/// 32-bit platforms. Concurrent writes are still safe with `SERIALIZED`, but can provoke
/// non-monotonic reads, i.e. a subsequent load may observe an older value than a previous load.
///
/// See crate [documentation](crate#serialized-writes).
#[derive(Debug)]
pub struct Immediate<const SERIALIZED: bool = false>;

/// The reclamation of a swapped-out Arc is deferred: it is retired, i.e. pushed to the domain's
/// list, and reclaimed later by [`DomainExt::reclaim`], which fails as long as a borrow still
/// exists.
///
/// The borrows' release is cheaper than with [`Immediate`], but the stored Arcs must be
/// `'static`, see [`Reclaimable`].
///
/// An instance is stored in the domain's list ([`NEW`](Self::NEW)), and notified of the retired
/// Arcs and of the node allocations, so it can trigger the reclamations, in the retiring thread or e.g. in a
/// background thread, see [`ThresholdReclamation`].
pub trait DeferredReclamation: Sized + Send + Sync + 'static {
    /// The instance stored in the domain's list.
    const NEW: Self;
    // TODO
    /// Whether the [`swap_static`](crate::atomic::AtomicArcPtr::swap_static) and
    /// [`compare_exchange_static`](crate::atomic::AtomicArcPtr::compare_exchange_static) writes
    /// keep the reads monotonic, `true` by default. Without them, i.e. with only detached writes,
    /// `false` saves a small overhead in the non-critical path of reads, and a larger one on 32-bit
    /// platforms. `*_static` writes are still safe with `false`, but can provoke non-monotonic
    /// reads, i.e. a subsequent load may observe an older value than a previous load.
    const MONOTONIC_STATIC_WRITES: bool = true;
    // TODO
    /// A state stored in each node of the domain, for its owner, e.g. the state of a reclamation
    /// run by the retiring thread, see [`DomainNodeRef::reclamation_state`]: default-constructed
    /// at the node allocation, kept across the node's owners, and dropped with the node, possibly
    /// by another thread.
    type NodeState: Default + Send;
    // TODO
    /// Called after the retire of an Arc, e.g. to trigger a reclamation above a threshold, see
    /// [`DomainList::reclaim`].
    fn on_retire<D: Domain<Reclamation = Self>>(&self);
    // TODO
    /// Called after a reclamation of the domain, with its result, which it may modify, e.g. to
    /// report in [`remaining`](ReclamationResult::remaining) the Arcs still retired in the whole
    /// domain, see [`DomainList::reclaim`].
    fn on_reclaim<D: Domain<Reclamation = Self>>(&self, _result: &mut ReclamationResult) {}
    // TODO
    /// Returns whether the domain has some retired Arcs, if the reclamation knows it, e.g. by
    /// counting them, see [`DomainList::has_retired`]; `None` by default, the retired Arcs of the
    /// domain being then looked up.
    fn has_retired<D: Domain<Reclamation = Self>>(&self) -> Option<bool> {
        None
    }
}

/// Arcs supported by the reclamation `R`, and thus storable in `AtomicArc` in a domain using `R`.
///
/// Only a [`DeferredReclamation`] implies a `'static` constraint, as the Arc must be retired if it
/// is still borrowed after a swap.
// Only required by `AtomicArc::new`/`none`, as `AtomicArc` is invariant in its Arc.
pub trait Reclaimable<R: Reclamation>: ArcPtr {}

impl<A: ArcPtr, const SERIALIZED: bool> Reclaimable<Immediate<SERIALIZED>> for A {}

impl<A: ArcPtr + 'static, R: DeferredReclamation> Reclaimable<R> for A {}

pub(crate) mod private {
    use crate::{
        domain::{AsymmetricBarriers, DeferredReclamation, Domain, Immediate, Sequential},
        reclamation::ReclamationResult,
    };

    pub trait Reclamation: Sized + Send + Sync + 'static {
        const DEFERRED: bool;
        // TODO
        /// Whether the `LOADING` payload of a pending load is a generation, or the `AtomicArc`
        /// address if the writes are serialized, see `Immediate`, or if the `*_static` writes may
        /// be non-monotonic, see `DeferredReclamation::MONOTONIC_STATIC_WRITES`.
        const LOADING_GENERATION: bool;
        const NEW: Self;
        type NodeState: Default + Send;
        fn on_retire<D: Domain<Reclamation = Self>>(&self) {}
        fn on_reclaim<D: Domain<Reclamation = Self>>(&self, _result: &mut ReclamationResult) {}
    }

    impl<const SERIALIZED: bool> Reclamation for Immediate<SERIALIZED> {
        const DEFERRED: bool = false;
        const LOADING_GENERATION: bool = !SERIALIZED;
        const NEW: Self = Immediate;
        type NodeState = ();
    }

    impl<R: DeferredReclamation> Reclamation for R {
        const DEFERRED: bool = true;
        // TODO
        // A reclamation may help the pending loads concurrently with the writes, see
        // `AtomicArcPtr::swap_static`; detached reclamations only invalidate them.
        const LOADING_GENERATION: bool = R::MONOTONIC_STATIC_WRITES;
        const NEW: Self = R::NEW;
        type NodeState = R::NodeState;
        #[inline(always)]
        fn on_retire<D: Domain<Reclamation = Self>>(&self) {
            DeferredReclamation::on_retire::<D>(self);
        }
        #[inline(always)]
        fn on_reclaim<D: Domain<Reclamation = Self>>(&self, result: &mut ReclamationResult) {
            DeferredReclamation::on_reclaim::<D>(self, result);
        }
    }

    pub trait Synchronization: 'static {
        const ASYMMETRIC_BARRIERS: bool;
        fn init_barriers();
        fn light_barrier();
        fn heavy_barrier();
    }

    impl Synchronization for Sequential {
        const ASYMMETRIC_BARRIERS: bool = false;
        fn init_barriers() {
            unreachable!("no barriers")
        }
        fn light_barrier() {
            unreachable!("no barriers")
        }
        fn heavy_barrier() {
            unreachable!("no barriers")
        }
    }

    impl<B: AsymmetricBarriers> Synchronization for B {
        const ASYMMETRIC_BARRIERS: bool = true;
        #[inline(always)]
        fn init_barriers() {
            B::init();
        }
        #[inline(always)]
        fn light_barrier() {
            B::light_barrier();
        }
        #[inline(always)]
        fn heavy_barrier() {
            B::heavy_barrier();
        }
    }
}

/// The domain's list.
///
/// See [`module`](self) documentation.
pub struct DomainList<D: Domain> {
    head: AtomicPtr<DomainNode<D>>,
    #[cfg(feature = "domain-gc")]
    active_nodes_and_reclamations: AtomicUsize,
    // TODO
    /// Number of ongoing synchronized reclamations, which may upgrade borrows; only used with
    /// asymmetric barriers and immediate reclamation.
    ongoing_reclamations: AtomicUsize,
    // TODO
    /// List of the retired Arcs.
    retired: RetiredList<D>,
    // TODO
    /// The reclamation instance, notified of the retired Arcs, see [`DeferredReclamation`].
    pub(crate) reclamation: D::Reclamation,
    _domain: PhantomData<D>,
}

impl<D: Domain> Default for DomainList<D> {
    fn default() -> Self {
        Self::new()
    }
}

impl<D: Domain> DomainList<D> {
    /// Constructs a new, empty `DomainList`.
    #[cfg_attr(loom, const_fn::const_fn(cfg(false)))]
    pub const fn new() -> Self {
        Self {
            head: AtomicPtr::new(NULL.cast()),
            #[cfg(feature = "domain-gc")]
            active_nodes_and_reclamations: AtomicUsize::new(0),
            ongoing_reclamations: AtomicUsize::new(0),
            retired: RetiredList::new(),
            reclamation: <D::Reclamation as private::Reclamation>::NEW,
            _domain: PhantomData,
        }
    }

    // TODO
    /// Returns the list of retired Arcs.
    #[inline(always)]
    pub(crate) fn retired_list(&self) -> &RetiredList<D> {
        &self.retired
    }

    // TODO
    /// Returns whether there are ongoing synchronized reclamations, see
    /// [`Self::ongoing_reclamation_guard`].
    #[inline(always)]
    pub(crate) fn has_ongoing_reclamations(&self) -> bool {
        // TODO
        // Acquire, so a concurrent upgrade done by a completed reclamation is not missed
        self.ongoing_reclamations.load(Acquire) != 0
    }

    // TODO
    /// Increments the number of ongoing reclamations, decrementing it when the guard is dropped.
    pub(crate) fn ongoing_reclamation_guard(&self) -> impl Drop + '_ {
        let ongoing = self.ongoing_reclamations.fetch_add(1, Relaxed);
        abort_before_overflow!(ongoing, "too many ongoing reclamations");
        // TODO
        // Release, so a guard drop observing no ongoing reclamation also observes its upgrades
        defer(|| {
            self.ongoing_reclamations.fetch_sub(1, Release);
        })
    }

    pub(crate) fn nodes(&self) -> Nodes<'_, D> {
        let guard = ListAccessGuard::new(self);
        Nodes {
            next: guard.head(),
            _guard: guard,
        }
    }

    pub(crate) fn nodes_or_allocate(&self) -> impl Iterator<Item = DomainNodeRef<D>> + '_ {
        struct AllocatedNode<D: Domain>(Option<DomainNodeRef<D>>);
        impl<D: Domain> Drop for AllocatedNode<D> {
            fn drop(&mut self) {
                if let Some(node) = self.0 {
                    unsafe { node.deallocate() }
                }
            }
        }
        let guard = ListAccessGuard::new(self);
        let mut node = None::<DomainNodeRef<D>>;
        let mut allocated_node = AllocatedNode(None);
        iter::from_fn(move || {
            // https://github.com/rust-lang/rust/issues/108808#issuecomment-3844459281
            let _ = &allocated_node; // CAPTURE THE FULL STRUCT!
            let node_ptr = node.map_or(&self.head, |n| node_field!(n.next));
            node = node.map_or_else(|| guard.head(), |n| n.next());
            if node.is_none() {
                let new_node =
                    (allocated_node.0).get_or_insert_with(|| DomainNodeRef::<D>::allocate());
                // TODO
                // SeqCst, so a reclamation traversing the list (with SeqCst loads, or after a
                // SeqCst fence) cannot miss a node, before a borrow stored in it, while the load of
                // the borrow misses the swap preceding the reclamation; with asymmetric barriers,
                // the light and heavy barriers ensure it.
                let success = if D::ASYMMETRIC_BARRIERS {
                    Release
                } else {
                    SeqCst
                };
                match node_ptr.compare_exchange(NULL.cast(), new_node.as_ptr(), success, Acquire) {
                    Ok(_) => node = allocated_node.0.take(),
                    Err(n) => node = unsafe { DomainNodeRef::new(n) },
                }
            }
            debug_assert!(node.is_some());
            node
        })
    }

    /// Reserves `node_count` nodes in the list.
    ///
    /// This method doesn't take into account if the nodes are acquired or not, it just makes sure
    /// there are at least `node_count` nodes allocated.
    pub fn reserve(&'static self, node_count: usize) {
        for _ in self.nodes_or_allocate().take(node_count) {}
    }

    /// Acquires a node from the list.
    ///
    /// If no node has been reserved or released, a new node is allocated.
    pub fn acquire_node(&self) -> DomainNodeRef<D> {
        for node in self.nodes_or_allocate() {
            if node.try_acquire() {
                core::mem::forget(ListAccessGuard::new(self));
                return node;
            }
        }
        unreachable!()
    }

    /// Releases the node, keeping it in the list for another thread to acquire it.
    ///
    /// # Safety
    ///
    /// The node must have been acquired from the list and not have been released yet.
    pub unsafe fn release_node(&self, node: DomainNodeRef<D>) {
        // SAFETY: same contract
        unsafe { node.release() };
        drop(ListAccessGuard(self));
    }

    /// Deallocates the list.
    ///
    /// # Safety
    ///
    /// All list's nodes must have been released, and no reclamation must be ongoing.
    pub unsafe fn deallocate(&self) {
        #[cfg(feature = "domain-gc")]
        debug_assert_eq!(self.active_nodes_and_reclamations.load(SeqCst), 0);
        // TODO
        // All the nodes being released, the retired Arcs are no longer borrowed. A retire by their
        // drops acquires a node for the current thread, released before the deallocation.
        if D::DEFERRED {
            while self.reclaim_impl().reclaimed > 0 {}
            D::release_thread_local_node();
        }
        let mut head = unsafe { DomainNodeRef::<D>::new(self.head.swap(NULL.cast(), SeqCst)) };
        while let Some(node) = head {
            #[allow(unused_unsafe)]
            let next = unsafe { DomainNodeRef::new(node_field!(node.next).load(Acquire)) };
            unsafe { node.deallocate() };
            head = next;
        }
    }

    /// Attempts to reclaim the retired Arcs of the domain.
    ///
    /// Returns the [`ReclamationResult`], e.g. the number of reclaimed Arcs.
    pub fn reclaim(&self) -> ReclamationResult
    where
        D::Reclamation: DeferredReclamation,
    {
        self.reclaim_impl()
    }

    fn reclaim_impl(&self) -> ReclamationResult {
        let mut result = self.retired.reclaim();
        private::Reclamation::on_reclaim::<D>(&self.reclamation, &mut result);
        result
    }

    /// Returns whether the domain has some retired Arcs to be reclaimed.
    ///
    /// The reclamation is asked first, see [`DeferredReclamation::has_retired`]; otherwise, the
    /// retired Arcs of the domain are looked up.
    pub fn has_retired(&self) -> bool
    where
        D::Reclamation: DeferredReclamation,
    {
        DeferredReclamation::has_retired::<D>(&self.reclamation)
            .unwrap_or_else(|| !self.retired_list().is_empty())
    }

    // TODO
    /// Returns the reclamation instance, e.g. to configure a `ThresholdReclamation`.
    pub fn reclamation(&self) -> &D::Reclamation
    where
        D::Reclamation: DeferredReclamation,
    {
        &self.reclamation
    }
}

impl<D: Domain> fmt::Debug for DomainList<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DomainList")
            .field("domain", &core::any::type_name::<D>())
            .field(
                "nodes",
                &fmt::from_fn(|f| f.debug_list().entries(self.nodes()).finish()),
            )
            .finish()
    }
}

// TODO
/// Iterator over the nodes of a list, which are not deallocated while it is alive, see
/// [`ListAccessGuard`].
pub(crate) struct Nodes<'a, D: Domain> {
    next: Option<DomainNodeRef<D>>,
    _guard: ListAccessGuard<'a, D>,
}

impl<D: Domain> Iterator for Nodes<'_, D> {
    type Item = DomainNodeRef<D>;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.next?;
        self.next = node.next();
        Some(node)
    }
}

struct ListAccessGuard<'a, D: Domain>(&'a DomainList<D>);

impl<'a, D: Domain> ListAccessGuard<'a, D> {
    fn new(list: &'a DomainList<D>) -> Self {
        #[cfg(feature = "domain-gc")]
        let active = (list.active_nodes_and_reclamations).fetch_add(1 << GC_FLAG, SeqCst);
        // Loom doesn't support SeqCst operations, so the Dekker with the GC, between this
        // increment and the head load, needs an explicit fence
        #[cfg(all(feature = "domain-gc", loom))]
        crate::loom::sync::atomic::fence(SeqCst);
        #[cfg(feature = "domain-gc")]
        abort_before_overflow!(active, "too many active nodes and reclamations");
        Self(list)
    }

    fn head(&self) -> Option<DomainNodeRef<D>> {
        #[cfg_attr(not(feature = "domain-gc"), allow(unused_mut))]
        let mut head = self.0.head.load(SeqCst);
        #[cfg(feature = "domain-gc")]
        if head.has_flag(GC_FLAG) {
            let new_head = head.without_flag(GC_FLAG);
            match self.0.head.compare_exchange(head, new_head, SeqCst, SeqCst) {
                Ok(_) => head = new_head,
                Err(h) => head = h,
            }
            debug_assert!(!head.has_flag(GC_FLAG));
        }
        unsafe { DomainNodeRef::new(head) }
    }
}

impl<D: Domain> Drop for ListAccessGuard<'_, D> {
    fn drop(&mut self) {
        // TODO
        // The last active guard reclaims the retired Arcs before the GC, as the rings must be empty
        // for the deallocation: while still counted, so the guards of the reclamations don't
        // trigger a nested GC. A retire by the drops acquires a node, which then prevents the GC
        // until its release.
        #[cfg(feature = "domain-gc")]
        if D::DEFERRED && self.0.active_nodes_and_reclamations.load(SeqCst) == 1 << GC_FLAG {
            while self.0.reclaim_impl().reclaimed > 0 {}
        }
        #[cfg(feature = "domain-gc")]
        if (self.0.active_nodes_and_reclamations).fetch_sub(1 << GC_FLAG, SeqCst) == 1 << GC_FLAG {
            if (self.0.active_nodes_and_reclamations)
                .compare_exchange(0, GC_FLAG, SeqCst, SeqCst)
                .is_err()
            {
                return;
            }
            let head_ptr = self.0.head.load(SeqCst);
            let gc_head_ptr = head_ptr.with_flag(GC_FLAG);
            let head = unsafe { DomainNodeRef::<D>::new(head_ptr) };
            if head.is_some() {
                self.0.head.store(gc_head_ptr, SeqCst);
                // Loom doesn't support SeqCst operations, see `ListAccessGuard::new`
                #[cfg(loom)]
                crate::loom::sync::atomic::fence(SeqCst);
                // TODO
                // The retired Arcs of the rings must have been reclaimed, see above
                if self.0.active_nodes_and_reclamations.load(SeqCst) == GC_FLAG
                    && iter::successors(head, |&node| node.next()).all(|n| {
                        !n.has_retired() && n.borrow_slots().all(|s| s.load(Acquire).is_null())
                    })
                    && (self.0.head)
                        .compare_exchange(gc_head_ptr, NULL.cast(), SeqCst, Relaxed)
                        .is_ok()
                {
                    let mut head = unsafe { DomainNodeRef::<D>::new(head_ptr) };
                    while let Some(node) = head {
                        head = node.next();
                        unsafe { node.deallocate() };
                    }
                } else {
                    self.0.head.store(head_ptr, SeqCst);
                }
            }
            self.0
                .active_nodes_and_reclamations
                .fetch_and(!GC_FLAG, SeqCst);
        }
    }
}

pub(crate) struct DomainNode<D: Domain> {
    next: AtomicPtr<DomainNode<D>>,
    in_use: AtomicUsize,
    atomic_arc_slot: AtomicUsize,
    /// Read on slot accesses and written on deallocation, so loom detects slot accesses that
    /// don't happen before the deallocation.
    #[cfg(loom)]
    alive: loom::cell::Cell<()>,
    // Next `LOADING` generation (ABA counter)
    next_loading_generation: Cell<usize>,
    // Wrapping around BORROW_SLOT_COUNT
    next_borrow_slot_idx: Cell<usize>,
    // TODO
    /// The state of the reclamation for the owner, see [`DomainNodeRef::reclamation_state`].
    reclamation_state: UnsafeCell<<D::Reclamation as private::Reclamation>::NodeState>,
    // TODO
    /// Ring of the Arcs retired by the owner, with a deferred reclamation, flagged with
    /// [`ACQUIRED`] by a reclamation, or [`NON_EMPTY`], see [`RetiredRing`].
    retired_ring: AtomicPtr<RetiredRingHeader>,
    // borrow slots + extra slot are stored at the end of DomainNode
}

/// A static reference to a domain's node.
///
/// It is guaranteed that `size_of::<Option<DomainNodeRef<D>>>() == size_of::<usize>()`.
///
/// See [`module`](self) documentation.
pub struct DomainNodeRef<D: Domain> {
    node: NonNull<DomainNode<D>>,
    _domain: PhantomData<D>,
}

impl<D: Domain> Clone for DomainNodeRef<D> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<D: Domain> Copy for DomainNodeRef<D> {}

impl<D: Domain> DomainNodeRef<D> {
    unsafe fn new(ptr: *const DomainNode<D>) -> Option<Self> {
        Some(Self {
            node: NonNull::new(ptr.cast_mut())?,
            _domain: PhantomData,
        })
    }

    /// Converts the node reference to a raw pointer.
    pub fn into_raw(self) -> NonNull<()> {
        self.node.cast()
    }

    /// Reconstructs a node reference from a raw pointer.
    ///
    /// # Safety
    ///
    /// The pointer must have been obtained from [`into_raw`](Self::into_raw).
    pub unsafe fn from_raw(ptr: NonNull<()>) -> Self {
        Self {
            node: ptr.cast(),
            _domain: PhantomData,
        }
    }

    // TODO
    /// Number of words per slot: the slot's `AtomicPtr`, followed by its releasing flag with
    /// asymmetric barriers and immediate reclamation.
    const SLOT_WORDS: usize = if D::RELEASING_FLAG { 2 } else { 1 };

    /// Returns the node allocation layout, and the offset of its slots.
    #[inline(always)]
    fn layout() -> (Layout, usize) {
        let slot_words = (D::BORROW_SLOT_COUNT + 1) * Self::SLOT_WORDS;
        let (layout, slots_offset) = Layout::new::<DomainNode<D>>()
            .extend(Layout::array::<AtomicPtr<()>>(slot_words).unwrap())
            .unwrap();
        // Cache-padded, to avoid false sharing with neighbor allocations
        let layout = (layout.align_to(align_of::<CachePadded<()>>()))
            .unwrap()
            .pad_to_align();
        (layout, slots_offset)
    }

    #[inline(always)]
    fn slot(self, idx: usize) -> SlotRef<D> {
        debug_assert!(idx <= D::BORROW_SLOT_COUNT);
        #[cfg(loom)]
        node_field!(self.alive).get();
        let (_, slots_offset) = Self::layout();
        // SAFETY: the slots are in bounds of the node allocation
        let slots = unsafe { self.as_ptr().cast::<u8>().add(slots_offset) }.cast::<AtomicPtr<()>>();
        SlotRef {
            // SAFETY: the index is in bounds of the node allocation
            ptr: unsafe { NonNull::new_unchecked(slots.add(idx * Self::SLOT_WORDS)) },
            _domain: PhantomData,
        }
    }

    fn allocate() -> DomainNodeRef<D> {
        let (layout, _) = Self::layout();
        // SAFETY: layout has non-zero size
        let ptr = unsafe { alloc_zeroed(layout) }.cast();
        let node = DomainNodeRef {
            node: NonNull::new(ptr).unwrap_or_else(|| handle_alloc_error(layout)),
            _domain: PhantomData,
        };
        // SAFETY: the field is in bounds of the allocation
        unsafe {
            let ptr = node.as_ptr();
            addr_of_mut!((*ptr).reclamation_state).write(UnsafeCell::default());
        }
        // loom atomics have an internal state, so they cannot be zero-initialized
        #[cfg(loom)]
        unsafe {
            let ptr = node.as_ptr();
            addr_of_mut!((*ptr).next).write(AtomicPtr::new(NULL.cast()));
            addr_of_mut!((*ptr).in_use).write(AtomicUsize::new(0));
            addr_of_mut!((*ptr).atomic_arc_slot).write(AtomicUsize::new(0));
            addr_of_mut!((*ptr).retired_ring).write(AtomicPtr::new(NULL.cast()));
            addr_of_mut!((*ptr).alive).write(loom::cell::Cell::new(()));
            for i in 0..=D::BORROW_SLOT_COUNT {
                let slot = node.slot(i).ptr.as_ptr();
                slot.write(AtomicPtr::new(NULL));
                if D::RELEASING_FLAG {
                    slot.add(1)
                        .cast::<AtomicBool>()
                        .write(AtomicBool::new(false));
                }
            }
        }
        node
    }

    unsafe fn deallocate(self) {
        // load `self.in_use` to avoid data race
        let in_use = node_field!(self.in_use).load(SeqCst);
        debug_assert_eq!(in_use, 0);
        debug_assert!(self.borrow_slots().all(|s| s.load(Relaxed).is_null()));
        debug_assert!(!self.has_retired());
        // TODO
        // A ring acquired by a reclamation, released or not, is still the node's one
        let ring = self
            .retired_ring()
            .load(Relaxed)
            .without_flag(ACQUIRED | NON_EMPTY);
        if let Some(ring) = NonNull::new(ring) {
            // SAFETY: the ring is allocated with `D`, and the node is no longer accessed
            unsafe { RetiredRing::<D>::from_raw(ring).deallocate() };
        }
        // SAFETY: the node is no longer accessed
        unsafe { ptr::drop_in_place(addr_of_mut!((*self.as_ptr()).reclamation_state)) };
        #[cfg(loom)]
        unsafe {
            let ptr = self.as_ptr();
            ptr::drop_in_place(addr_of_mut!((*ptr).next));
            ptr::drop_in_place(addr_of_mut!((*ptr).in_use));
            ptr::drop_in_place(addr_of_mut!((*ptr).atomic_arc_slot));
            ptr::drop_in_place(addr_of_mut!((*ptr).retired_ring));
            for i in 0..=D::BORROW_SLOT_COUNT {
                let slot = self.slot(i).ptr.as_ptr();
                ptr::drop_in_place(slot);
                if D::RELEASING_FLAG {
                    ptr::drop_in_place(slot.add(1).cast::<AtomicBool>());
                }
            }
            (*ptr).alive.set(());
            // alive is accessed in self.slot so it must be dropped after
            ptr::drop_in_place(addr_of_mut!((*ptr).alive));
        }
        let (layout, _) = Self::layout();
        unsafe { dealloc(self.as_ptr().cast(), layout) }
    }

    fn try_acquire(self) -> bool {
        node_field!(self.in_use).load(Relaxed) == 0
            && node_field!(self.in_use)
                // Acquire load for `next_slot` synchronization
                .compare_exchange(0, IN_USE, SeqCst, Relaxed)
                .is_ok()
    }

    unsafe fn release(self) {
        // Release store for `next_slot` synchronization + SeqCst for `deallocate` synchronization
        node_field!(self.in_use).fetch_and(!IN_USE, SeqCst);
    }

    #[cfg(any(not(target_pointer_width = "64"), hazarc_test_generation_wrap))]
    pub(crate) fn reclamation_guard(self) -> impl Drop {
        let in_use = node_field!(self.in_use).fetch_add(1 << IN_USE, SeqCst);
        abort_before_overflow!(in_use, "too many concurrent reclamations");
        defer(move || {
            node_field!(self.in_use).fetch_sub(1 << IN_USE, SeqCst);
        })
    }

    fn as_ptr(self) -> *mut DomainNode<D> {
        self.node.as_ptr()
    }

    fn next(self) -> Option<DomainNodeRef<D>> {
        // TODO
        // SeqCst, see `DomainList::nodes_or_allocate`; with asymmetric barriers or without
        // `SEQ_CST_LOAD_IS_FREE`, the heavy barrier or the SeqCst fence executed before the
        // reclamation's scan ensures it.
        let ordering = if D::ASYMMETRIC_BARRIERS || !SEQ_CST_LOAD_IS_FREE {
            Acquire
        } else {
            SeqCst
        };
        #[allow(unused_unsafe)]
        unsafe {
            Self::new(node_field!(self.next).load(ordering))
        }
    }

    /// Returns the borrow slots, followed by the extra slot.
    #[inline(always)]
    pub(crate) fn borrow_slots(self) -> impl Iterator<Item = SlotRef<D>> + Clone {
        (0..=D::BORROW_SLOT_COUNT).map(move |idx| self.slot(idx))
    }

    /// Returns the next borrow slot in round-robin order, never the extra slot.
    #[inline(always)]
    pub(crate) fn next_borrow_slot(self) -> SlotRef<D> {
        assert!(D::BORROW_SLOT_COUNT > 0, "no borrow slot");
        let slot_idx = match D::BORROW_SLOT_COUNT {
            1 => 0,
            _ => node_field!(self.next_borrow_slot_idx).get(),
        };
        // SAFETY: the index is always wrapped around `BORROW_SLOT_COUNT`
        // It lets the compiler know that the slot is not the extra slot.
        unsafe { hint::assert_unchecked(slot_idx < D::BORROW_SLOT_COUNT) };
        self.slot(slot_idx)
    }

    /// Sets the next borrow slot in round-robin order after the given one.
    ///
    /// # Safety
    ///
    /// `slot` must be one of the node's borrow slots, but not the extra slot.
    #[inline(always)]
    pub(crate) unsafe fn set_next_borrow_slot_after(self, slot: SlotRef<D>) {
        // SAFETY: same function contract
        let slot_words =
            unsafe { (slot.ptr.as_ptr()).offset_from_unsigned(self.slot(0).ptr.as_ptr()) };
        let slot_idx = slot_words / Self::SLOT_WORDS;
        // SAFETY: same function contract
        unsafe { hint::assert_unchecked(slot_idx < D::BORROW_SLOT_COUNT) };
        if D::BORROW_SLOT_COUNT > 1 {
            node_field!(self.next_borrow_slot_idx).set(if D::BORROW_SLOT_COUNT.is_power_of_two() {
                (slot_idx + 1) % D::BORROW_SLOT_COUNT
            } else if slot_idx + 1 == D::BORROW_SLOT_COUNT {
                0
            } else {
                slot_idx + 1
            });
        }
    }

    /// Returns the extra slot, following the borrow slots.
    #[inline(always)]
    pub(crate) fn extra_slot(self) -> SlotRef<D> {
        self.slot(D::BORROW_SLOT_COUNT)
    }

    /// Returns whether the given slot is the extra slot.
    #[inline(always)]
    pub(crate) fn is_extra_slot(self, slot: SlotRef<D>) -> bool {
        slot.ptr == self.extra_slot().ptr
    }

    node_field_getter!(atomic_arc_slot: AtomicUsize);
    node_field_getter!(next_loading_generation: Cell<usize>);
    node_field_getter!(retired_ring: AtomicPtr<RetiredRingHeader>);

    // TODO
    /// Returns the state of the domain's reclamation stored in the node, see
    /// [`DeferredReclamation::NodeState`].
    ///
    /// # Safety
    ///
    /// The node must be owned by the current thread (acquired and not released), and the
    /// reference must not be used after its release.
    pub unsafe fn reclamation_state(
        self,
    ) -> &'static <D::Reclamation as DeferredReclamation>::NodeState
    where
        D::Reclamation: DeferredReclamation,
    {
        // SAFETY: same contract; the types are the same, see the blanket `private::Reclamation`
        #[allow(unused_unsafe)]
        unsafe {
            &*node_field!(self.reclamation_state).get().cast()
        }
    }

    // TODO
    /// Returns whether the node's ring has retired Arcs to reclaim; only without owner nor
    /// reclamation, e.g. for the `domain-gc` deallocation, see [`RetiredRingHeader::is_empty`].
    pub(crate) fn has_retired(self) -> bool {
        let ring = self
            .retired_ring()
            .load(Relaxed)
            .without_flag(ACQUIRED | NON_EMPTY);
        // SAFETY: the ring is not freed without owner nor reclamation
        unsafe { ring.as_ref() }.map_or(false, |ring| !ring.is_empty())
    }
}

impl<D: Domain> fmt::Debug for DomainNodeRef<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let in_use = node_field!(self.in_use).load(Relaxed);
        f.debug_struct("DomainNodeRef")
            .field("domain", &core::any::type_name::<D>())
            .field("in_use", &(in_use & IN_USE != 0))
            .field("ongoing_reclamations", &(in_use >> IN_USE))
            .field(
                "borrow_slots",
                &fmt::from_fn(|f| {
                    let slots = self.borrow_slots().take(D::BORROW_SLOT_COUNT);
                    f.debug_list().entries(slots).finish()
                }),
            )
            .field("extra_slot", &self.extra_slot())
            .finish_non_exhaustive()
    }
}

// TODO
/// A reference to a borrow slot, dereferencing to its tagged pointer.
///
/// With asymmetric barriers and immediate reclamation, each slot is followed by its releasing
/// flag, see [`releasing`](Self::releasing).
pub(crate) struct SlotRef<D> {
    ptr: NonNull<AtomicPtr<()>>,
    _domain: PhantomData<D>,
}

// SAFETY: the slot is only accessed through atomics
unsafe impl<D> Send for SlotRef<D> {}
// SAFETY: the slot is only accessed through atomics
unsafe impl<D> Sync for SlotRef<D> {}

impl<D> Clone for SlotRef<D> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<D> Copy for SlotRef<D> {}

impl<D: Domain> SlotRef<D> {
    #[inline(always)]
    pub(crate) fn releasing(&self) -> &AtomicBool {
        assert!(D::RELEASING_FLAG, "no releasing flag");
        unsafe { &*self.ptr.as_ptr().add(1).cast::<AtomicBool>() }
    }
}

impl<D> Deref for SlotRef<D> {
    type Target = AtomicPtr<()>;
    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        // SAFETY: the slot is valid as long as its node is not deallocated
        unsafe { self.ptr.as_ref() }
    }
}

impl<D: Domain> fmt::Debug for SlotRef<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("SlotRef");
        debug.field("ptr", &**self);
        if D::RELEASING_FLAG {
            debug.field("releasing", self.releasing());
        }
        debug.finish()
    }
}

// TODO
/// Declares a domain using standard thread-local storage.
///
/// # Parameters
///
/// Optional parameters, in any order:
/// - `slots`: the number of borrow slots, see [`Domain::BORROW_SLOT_COUNT`]; defaults to
///   [`DEFAULT_BORROW_SLOT_COUNT`].
/// - `synchronization`: see [`Domain::Synchronization`]; defaults to [`Sequential`].
/// - `reclamation`: see [`Domain::Reclamation`]; defaults to [`Immediate`].
///
/// # Examples
///
/// ```rust
/// # struct Membarrier;
/// # unsafe impl hazarc::domain::AsymmetricBarriers for Membarrier {
/// #     fn light_barrier() {
/// #         unimplemented!()
/// #     }
/// #     fn heavy_barrier() {
/// #         unimplemented!()
/// #     }
/// # }
/// hazarc::domain!(pub(crate) MyDomain);
/// hazarc::domain!(pub(crate) MyDomain2(slots = 2));
/// hazarc::domain!(pub(crate) MyDomain3(slots = 2, synchronization = Membarrier));
/// hazarc::domain!(pub(crate) MyDomain4(reclamation = hazarc::domain::ThresholdReclamation, slots = 2));
/// hazarc::domain!(pub(crate) MyDomain5(reclamation = hazarc::domain::Immediate<true>));
/// ```
#[macro_export]
macro_rules! domain {
    ($(#[$attrs:meta])* $vis:vis $name:ident $(($($params:tt)*))?) => {
        $crate::__domain_params!(__domain [$(#[$attrs])* $vis $name] [] $($($params)*)?);
    };
}

// TODO
/// Parses the parameters of domain macros, in any order, and calls the given macro with the
/// domain's name followed by `(slots, synchronization, reclamation)`, using default
/// values for the missing ones.
#[doc(hidden)]
#[macro_export]
macro_rules! __domain_params {
    ($macro:ident $prefix:tt $suffix:tt $($params:tt)*) => {
        $crate::__domain_params!(@parse $macro $prefix $suffix [] [] [] $($params)*);
    };
    (@parse $macro:ident $prefix:tt $suffix:tt [] $synchronization:tt $reclamation:tt slots = $slots:expr $(, $($params:tt)*)?) => {
        $crate::__domain_params!(@parse $macro $prefix $suffix [$slots] $synchronization $reclamation $($($params)*)?);
    };
    (@parse $macro:ident $prefix:tt $suffix:tt $slots:tt [] $reclamation:tt synchronization = $synchronization:ty $(, $($params:tt)*)?) => {
        $crate::__domain_params!(@parse $macro $prefix $suffix $slots [$synchronization] $reclamation $($($params)*)?);
    };
    (@parse $macro:ident $prefix:tt $suffix:tt $slots:tt $synchronization:tt [] reclamation = $reclamation:ty $(, $($params:tt)*)?) => {
        $crate::__domain_params!(@parse $macro $prefix $suffix $slots $synchronization [$reclamation] $($($params)*)?);
    };
    (@parse $macro:ident $prefix:tt $suffix:tt [] $synchronization:tt $reclamation:tt) => {
        $crate::__domain_params!(@parse $macro $prefix $suffix [$crate::domain::DEFAULT_BORROW_SLOT_COUNT] $synchronization $reclamation);
    };
    (@parse $macro:ident $prefix:tt $suffix:tt $slots:tt [] $reclamation:tt) => {
        $crate::__domain_params!(@parse $macro $prefix $suffix $slots [$crate::domain::Sequential] $reclamation);
    };
    (@parse $macro:ident $prefix:tt $suffix:tt $slots:tt $synchronization:tt []) => {
        $crate::__domain_params!(@parse $macro $prefix $suffix $slots $synchronization [$crate::domain::Immediate]);
    };
    (@parse $macro:ident [$($prefix:tt)*] [$($suffix:tt)*] [$($slots:tt)+] [$($synchronization:tt)+] [$($reclamation:tt)+]) => {
        $crate::$macro!($($prefix)* ($($slots)+, $($synchronization)+, $($reclamation)+) $($suffix)*);
    };
}

#[doc(hidden)]
pub use crossbeam_utils::CachePadded as __CachePadded;

/// SeqCst loads are plain loads on x86, but not on other architectures (e.g. `ldar` on ARMv8,
/// `hwsync` on POWER).
pub(crate) const SEQ_CST_LOAD_IS_FREE: bool =
    cfg!(any(target_arch = "x86", target_arch = "x86_64"));

/// Implements the domain's thread-local node storage, with `with_local` and `register_release`
/// methods.
///
/// The node is stored in a destructor-less thread-local, so its access is not checked, and a
/// second thread-local releases it when the thread exits.
#[cfg(not(loom))]
#[doc(hidden)]
#[macro_export]
macro_rules! __thread_local_node {
    ($name:ident) => {
        impl $name {
            #[doc(hidden)]
            #[inline(always)]
            fn with_local<R>(f: impl FnOnce(&::std::cell::Cell<::std::option::Option<$crate::domain::DomainNodeRef<Self>>>) -> R) -> R {
                ::std::thread_local! {
                    static LOCAL: ::std::cell::Cell<::std::option::Option<$crate::domain::DomainNodeRef<$name>>> = const { ::std::cell::Cell::new(None) };
                }
                LOCAL.with(f)
            }
            #[doc(hidden)]
            fn register_release() {
                struct NodeGuard;
                impl Drop for NodeGuard {
                    fn drop(&mut self) {
                        <$name as $crate::domain::DomainExt>::release_thread_local_node();
                    }
                }
                ::std::thread_local! {
                    static GUARD: NodeGuard = const { NodeGuard };
                }
                GUARD.try_with(|_| ()).ok();
            }
        }
    };
}

/// Implements the domain's thread-local node storage, with `with_local` and `register_release`
/// methods.
///
/// Loom makes all thread-locals inaccessible before dropping them, so the node release cannot
/// read another thread-local; a single thread-local releases the node in its destructor.
#[cfg(loom)]
#[doc(hidden)]
#[macro_export]
macro_rules! __thread_local_node {
    ($name:ident) => {
        impl $name {
            #[doc(hidden)]
            fn with_local<R>(f: impl FnOnce(&::core::cell::Cell<::core::option::Option<$crate::domain::DomainNodeRef<Self>>>) -> R) -> R {
                $crate::__loom::thread_local! {
                    static LOCAL: $crate::domain::__LocalNode<$name> = $crate::domain::__LocalNode::default();
                }
                LOCAL.with(|local| f(&local.0))
            }
            #[doc(hidden)]
            fn register_release() {}
        }
    };
}

/// Thread-local node releasing the node on drop, see `__thread_local_node`.
#[cfg(loom)]
#[doc(hidden)]
#[derive(Debug)]
pub struct __LocalNode<D: Domain>(pub Cell<Option<DomainNodeRef<D>>>);

#[cfg(loom)]
impl<D: Domain> Default for __LocalNode<D> {
    fn default() -> Self {
        Self(Cell::new(None))
    }
}

#[cfg(loom)]
impl<D: Domain> Drop for __LocalNode<D> {
    fn drop(&mut self) {
        if let Some(node) = self.0.take() {
            unsafe { D::static_list().release_node(node) };
        }
    }
}

/// Returns the domain's static list, using loom's `lazy_static` with `cfg(loom)`.
#[cfg(not(loom))]
#[doc(hidden)]
#[macro_export]
macro_rules! __static_list {
    ($name:ident) => {{
        // TODO
        // The ongoing reclamation count and the retired stack may be accessed a lot in read-write.
        // The padding is here rather than in `DomainList`, so a handwritten domain doesn't have to
        // pay for it in static memory.
        static LIST: $crate::domain::__CachePadded<$crate::domain::DomainList<$name>> =
            $crate::domain::__CachePadded::new($crate::domain::DomainList::new());
        &*LIST
    }};
}

/// Returns the domain's static list, using loom's `lazy_static` with `cfg(loom)`.
#[cfg(loom)]
#[doc(hidden)]
#[macro_export]
macro_rules! __static_list {
    ($name:ident) => {{
        $crate::__loom::lazy_static! {
            static ref LIST: $crate::domain::DomainList<$name> = $crate::domain::DomainList::new();
        }
        &*LIST
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! __domain {
    ($(#[$attrs:meta])* $vis:vis $name:ident($borrow_slot_count:expr, $synchronization:ty, $reclamation:ty)) => {
        $(#[$attrs])*
        #[derive(Debug)]
        $vis struct $name;
        $crate::__thread_local_node!($name);
        unsafe impl $crate::domain::Domain for $name {
            const BORROW_SLOT_COUNT: usize = $borrow_slot_count;
            type Synchronization = $synchronization;
            type Reclamation = $reclamation;
            #[inline(always)]
            fn static_list() -> &'static $crate::domain::DomainList<Self> {
                $crate::__static_list!($name)
            }
            #[inline(always)]
            fn get_thread_local_node() -> ::std::option::Option<$crate::domain::DomainNodeRef<Self>> {
                $name::with_local(::std::cell::Cell::get)
            }
            unsafe fn set_thread_local_node(node: Option<$crate::domain::DomainNodeRef<Self>>) {
                $name::with_local(|cell| cell.set(node));
                $name::register_release();
            }
        }
    };
}

/// Declares a domain using POSIX pthread API.
///
/// Parameters are the same as [`domain!`](crate::domain!).
///
/// # Examples
///
/// ```rust
/// hazarc::pthread_domain!(pub(crate) MyDomain(slots = 2));
/// ```
///
/// # Unsafe use
///
/// Pthread thread-local key requires an initial call to `pthread_key_create`, often synchronized
/// with `pthread_once`. This is done in every `Domain` method of the generated domain, with a
/// runtime cost.
///
/// It is possible to declare an unsafe domain skipping this call. However, it requires to call
/// the generated `pthread_key_create` before any use of it.
///
/// ```rust
/// // Requires to call `MyUnsafeDomain::pthread_key_create` before any use of it.
/// hazarc::pthread_domain!(pub(crate) MyUnsafeDomain(slots = 2); unsafe { Self::pthread_key_already_created() });
/// ```
///
/// *The purpose of this convoluted syntax is to trigger unsafe-related lints,
/// like `clippy::undocumented_unsafe_blocks`. Any other expression than
/// `Self::pthread_key_create()` and `Self::pthread_key_already_created()`
/// will trigger a runtime panic.*
#[cfg(all(feature = "pthread-domain", unix))]
#[macro_export]
macro_rules! pthread_domain {
    ($(#[$attrs:meta])* $vis:vis $name:ident $(($($params:tt)*))?; $init:expr) => {
        $crate::__domain_params!(__pthread_domain [$(#[$attrs])* $vis $name] [; $init] $($($params)*)?);
    };
    ($(#[$attrs:meta])* $vis:vis $name:ident $(($($params:tt)*))?) => {
        $crate::__domain_params!(__pthread_domain [$(#[$attrs])* $vis $name] [; Self::pthread_key_create()] $($($params)*)?);
    };
}

#[cfg(all(feature = "pthread-domain", unix))]
#[doc(hidden)]
#[macro_export]
macro_rules! __pthread_domain {
    ($(#[$attrs:meta])* $vis:vis $name:ident($borrow_slot_count:expr, $synchronization:ty, $reclamation:ty); $init:expr) => {
        $(#[$attrs])*
        #[derive(Debug)]
        $vis struct $name;
        impl $name {
            #[doc(hidden)]
            #[inline(always)]
            fn key() -> *mut $crate::libc::pthread_key_t {
                static mut KEY: ::core::mem::MaybeUninit<$crate::libc::pthread_key_t> = core::mem::MaybeUninit::uninit();
                #[allow(unused_unsafe)] // `addr_of_mut!` on a `static mut` is safe since 1.82
                let key = unsafe { ::core::ptr::addr_of_mut!(KEY) };
                key.cast()
            }
            #[inline(always)]
            pub unsafe fn pthread_key_already_created() -> impl ::core::any::Any {
                pub struct Created;
                Created
            }
            #[inline]
            pub fn pthread_key_create() -> impl ::core::any::Any {
                unsafe extern "C" fn make_key() {
                    unsafe extern "C" fn release_node(ptr: *mut $crate::libc::c_void) {
                        if let Some(ptr) = ::core::ptr::NonNull::new(ptr) {
                            let node = unsafe { $crate::domain::DomainNodeRef::from_raw(ptr.cast()) };
                            unsafe { <$name as $crate::domain::Domain>::static_list().release_node(node) };
                        }
                    }
                    unsafe { $crate::libc::pthread_key_create($name::key(), Some(release_node)) };
                }
                static mut KEY_ONCE: $crate::libc::pthread_once_t = $crate::libc::PTHREAD_ONCE_INIT;
                #[allow(clippy::missing_transmute_annotations)] // signature is different across platforms
                unsafe { $crate::libc::pthread_once(::core::ptr::addr_of_mut!(KEY_ONCE), ::core::mem::transmute(make_key as unsafe extern "C" fn())) };
                unsafe { Self::pthread_key_already_created() }
            }
        }
        unsafe impl $crate::domain::Domain for $name {
            const BORROW_SLOT_COUNT: usize = $borrow_slot_count;
            type Synchronization = $synchronization;
            type Reclamation = $reclamation;
            #[inline(always)]
            fn static_list() -> &'static $crate::domain::DomainList<Self> {
                $crate::__static_list!($name)
            }
            #[inline(always)]
            fn get_thread_local_node() -> ::core::option::Option<$crate::domain::DomainNodeRef<Self>> {
                fn type_id<T: ::core::any::Any>(_: T) -> ::core::any::TypeId {
                    ::core::any::TypeId::of::<T>()
                }
                assert_eq!(type_id($init), type_id(unsafe { Self::pthread_key_already_created() }));
                let ptr = unsafe { ::core::ptr::NonNull::new($crate::libc::pthread_getspecific(*Self::key())) }?;
                Some(unsafe { $crate::domain::DomainNodeRef::from_raw(ptr.cast()) })
            }
            unsafe fn set_thread_local_node(node: Option<$crate::domain::DomainNodeRef<Self>>) {
                fn type_id<T: ::core::any::Any>(_: T) -> ::core::any::TypeId {
                    ::core::any::TypeId::of::<T>()
                }
                assert_eq!(type_id($init), type_id(unsafe { Self::pthread_key_already_created() }));
                let node_ptr = node.map_or(::core::ptr::null(), |n| n.into_raw().as_ptr().cast());
                unsafe { $crate::libc::pthread_setspecific(*$name::key(), node_ptr) };
            }
        }
    };
}

#[cfg(all(test, not(loom)))]
mod tests {
    use crate::domain::{Domain, ListAccessGuard};
    #[cfg(feature = "domain-gc")]
    use crate::utils::NULL;
    #[cfg(feature = "domain-gc")]
    use crate::{loom::sync::atomic::Ordering::Relaxed, msrv::ptr};

    #[test]
    fn node_reuse() {
        #[cfg(all(feature = "pthread-domain", unix))]
        pthread_domain!(TestDomain(slots = 2));
        #[cfg(not(all(feature = "pthread-domain", unix)))]
        domain!(TestDomain(slots = 2));
        let list = TestDomain::static_list();
        let _guard = ListAccessGuard::new(list); // prevent gc
        let node1 = list.acquire_node();
        unsafe { list.release_node(node1) };
        let node2 = list.acquire_node();
        let node3 = list.acquire_node();
        assert_eq!(node2.into_raw(), node1.into_raw());
        assert_ne!(node3.into_raw(), node1.into_raw());
        unsafe { list.release_node(node2) };
        unsafe { list.release_node(node3) };
    }

    #[test]
    fn reserve() {
        #[cfg(all(feature = "pthread-domain", unix))]
        pthread_domain!(TestDomain(slots = 2));
        #[cfg(not(all(feature = "pthread-domain", unix)))]
        domain!(TestDomain(slots = 2));
        let list = TestDomain::static_list();
        let _guard = ListAccessGuard::new(list); // prevent gc
        let node = list.acquire_node();
        // The acquired node is counted in the reserved ones
        list.reserve(4);
        assert_eq!(list.nodes().count(), 4);
        unsafe { list.release_node(node) };
    }

    #[test]
    fn deallocation() {
        #[cfg(all(feature = "pthread-domain", unix))]
        pthread_domain!(TestDomain(slots = 2));
        #[cfg(not(all(feature = "pthread-domain", unix)))]
        domain!(TestDomain(slots = 2));
        let list = TestDomain::static_list();
        let guard = ListAccessGuard::new(list); // prevent gc
        let node = list.acquire_node();
        unsafe { list.release_node(node) };
        assert_eq!(list.nodes().count(), 1);
        drop(guard);
        #[cfg(not(feature = "domain-gc"))]
        unsafe {
            list.deallocate();
        }
        assert_eq!(list.nodes().count(), 0);
    }

    /// A released node with a borrow must not be deallocated by the GC.
    #[cfg(feature = "domain-gc")]
    #[test]
    fn no_deallocation_with_borrow() {
        #[cfg(all(feature = "pthread-domain", unix))]
        pthread_domain!(TestDomain(slots = 1));
        #[cfg(not(all(feature = "pthread-domain", unix)))]
        domain!(TestDomain(slots = 1));
        let list = TestDomain::static_list();
        let node = list.acquire_node();
        let slot = node.borrow_slots().next().unwrap();
        slot.store(ptr::without_provenance_mut(4), Relaxed);
        // The release triggers the GC
        unsafe { list.release_node(node) };
        // The count triggers the GC again when its list access guard is dropped
        assert_eq!(list.nodes().count(), 1);
        slot.store(NULL, Relaxed);
        unsafe { list.release_node(list.acquire_node()) };
        assert_eq!(list.nodes().count(), 0);
    }
}

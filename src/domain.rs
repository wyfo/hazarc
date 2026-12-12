//! Globally allocated helper for the `Atomic` algorithm.
//!
//! A domain maintains a global state [`DomainState`], with a list of per-thread nodes. Each thread
//! participating in the domain usually caches a node reference [`DomainNodeRef`] into a
//! thread-local storage.
//! The [`Domain`] trait gives an interface to access the domain's state and nodes.
// TODO
//! Each domain's node can protect [`Domain::PROTECTIONS_PER_NODE`] Arcs, which allows
//! [`Atomic::load`](crate::Atomic::load) to return a guard without having to increment the Arc's
//! reference count. Beyond it, `Atomic::load` falls back to cloning the Arc, so the number of
//! guards is not limited.
//!
//! Domains are isolated from each other, removing contention between `Atomic` using different
//! domains.
//!
//! A `Domain` also specifies the parameters of the algorithm used by all the `Atomic`s in the
//! domain, allowing different algorithm variants to be used for different use cases.
//!
//! The name "domain" comes from hazard pointer's domain terminology from which it is inspired.
//!
//! # Examples
//!
//! A domain is a type implementing [`Domain`], with a static [`DomainState`] and a thread-local
//! [`DomainNodeStorage`]. The thread-local node is a const thread-local without destructor, so
//! its access has no lazy initialization check, released at the thread's exit by the destructor
//! of a second thread-local, registered when the node is acquired.
//!
//! ```rust
//! use std::{
//!     cell::Cell,
//!     mem::{DropGuard, ManuallyDrop},
//!     sync::Arc,
//!     thread::LocalKey,
//! };
//!
//! use hazarc::{
//!     domain::{Domain, DomainExt, DomainNode, DomainState, Immediate, Sequential},
//!     Atomic,
//! };
//!
//! struct MyDomain;
//! impl Domain for MyDomain {
//!     const PROTECTIONS_PER_NODE: usize = 8;
//!     type Synchronization = Sequential;
//!     type Reclamation = Immediate;
//!     type NodeStorage = &'static LocalKey<ManuallyDrop<Cell<Option<DomainNode<Self>>>>>;
//!     fn state() -> &'static DomainState<Self> {
//!         static STATE: DomainState<MyDomain> = DomainState::new();
//!         &STATE
//!     }
//!     fn thread_node_storage() -> Self::NodeStorage {
//!         thread_local! {
//!             static NODE: ManuallyDrop<Cell<Option<DomainNode<MyDomain>>>> =
//!                 const { ManuallyDrop::new(Cell::new(None)) };
//!         }
//!         &NODE
//!     }
//!     fn on_thread_node_acquired() {
//!         thread_local! {
//!             static GUARD: DropGuard<(), fn(())> =
//!                 DropGuard::new((), |_| MyDomain::release_thread_node());
//!         }
//!         GUARD.try_with(|_| ()).ok();
//!     }
//! }
//!
//! type MyAtomic<T> = Atomic<Arc<T>, MyDomain>;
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
//! With a deferred reclamation, each node also holds a ring of the Arcs retired by its thread,
//! which are dropped by their reclamation, or by the list's deallocation.

use alloc::alloc::{alloc_zeroed, dealloc, handle_alloc_error};
#[cfg(any(loom, feature = "default-domain"))]
use core::ptr::addr_of_mut;
use core::{
    alloc::Layout,
    any::TypeId,
    borrow::Borrow,
    cell::{Cell, UnsafeCell},
    iter,
    marker::PhantomData,
    mem::{self, ManuallyDrop},
    ops::Deref,
    ptr::NonNull,
};

use crossbeam_utils::CachePadded;

#[allow(unused_imports)]
use crate::msrv::{prelude::*, AtomicPtrExt, NonNullExt, OptionNonNullExt, StrictProvenance};
use crate::{
    arc::ArcPtr,
    atomic::Atomic,
    loom::sync::atomic::{
        AtomicBool, AtomicPtr, AtomicUsize,
        Ordering::{Acquire, Relaxed, Release, SeqCst},
    },
    msrv::{fmt, hint, ptr},
    reclamation::{RetiredList, RetiredRing, RetiredRingHeader, Swapped, ACQUIRED, NON_EMPTY},
    utils::{abort_before_overflow, defer, LoadAcquire, TaggedPtr, NULL},
};

// TODO
/// Flag of a node's `next` pointer: the node is acquired.
const IN_USE: usize = 0b1;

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

/// Accessors for the domain's state and thread-local node, and parameters of the
/// `Atomic` algorithm.
///
/// [`DomainExt`] methods can be used to handle domain's node lifecycle, and reclaim the retired
/// Arcs.
///
/// See [`module`](self) documentation.
pub trait Domain: Sized + Send + Sync + 'static {
    // TODO
    /// Whether the domain is `DefaultDomain`, whose number of protections per node can be changed
    /// at runtime, until the allocation of the first node, with
    /// `DefaultDomain::set_protections_per_node`; the reclamation goes through a vtable
    /// instantiated for the number set, so its scan keeps a constant number of slots.
    #[doc(hidden)]
    #[cfg(feature = "default-domain")]
    const DEFAULT_DOMAIN: bool = false;
    // TODO
    /// Maximal number of Arcs protected at the same time by the guards of a node, i.e. loaded
    /// without incrementing their reference count; beyond it, [`Atomic::load`](crate::Atomic::load)
    /// clones the Arc. A node has one more protection, dedicated to
    /// [`Atomic::load_transient`](crate::Atomic::load_transient).
    const PROTECTIONS_PER_NODE: usize;
    /// Synchronization of `Atomic` operations: [`Sequential`] for sequentially consistent
    /// operations, or an [`AsymmetricBarriers`] implementation.
    ///
    /// See crate [documentation](crate#synchronization-and-memory-ordering).
    type Synchronization: Synchronization;
    /// Whether the reclamation of the Arcs swapped out of `Atomic` is [`Immediate`], or deferred
    /// with a [`DeferredReclamation`] implementation.
    ///
    /// See crate [documentation](crate#reclamation).
    type Reclamation: Reclamation;
    // TODO
    /// The storage of the domain's thread-local node, see [`DomainNodeStorage`].
    type NodeStorage: DomainNodeStorage<Domain = Self>;
    /// Returns the domain's state.
    // TODO
    ///
    /// It is always the same: the first use of a second state of the domain panics, see
    /// [`DomainState`].
    fn state() -> &'static DomainState<Self>;
    // TODO
    /// Returns the storage of the domain's thread-local node, see [`DomainNodeStorage`].
    fn thread_node_storage() -> Self::NodeStorage;
    // TODO
    /// Called when the current thread gets a thread-local node while it had none (see
    /// [`thread_node_storage`](Self::thread_node_storage)), i.e. when hazarc acquires it
    /// (including [`DomainExt::acquire_thread_node`]) or by [`DomainExt::replace_thread_node`],
    /// e.g. to register its release at the thread's exit; not called by
    /// [`DomainExt::acquire_node`]. Does nothing by default.
    ///
    /// The release of the nodes is not required: a node never released is just not reused by
    /// another thread.
    ///
    /// It must not release the node just acquired; otherwise, hazarc will panic.
    fn on_thread_node_acquired() {}
}

/// [`Domain`] utility methods to handle domain's node lifecycle and retired Arcs reclamation.
pub trait DomainExt: Domain {
    // TODO
    /// Acquires a node from the domain's state, released when dropped.
    ///
    /// If no node has been reserved or released, a new node is allocated.
    fn acquire_node() -> DomainNode<Self> {
        DomainNode(Self::state().acquire_node())
    }
    // TODO
    /// Ensures that at least `node_count` nodes are allocated in the domain's state, acquired or
    /// not.
    fn preallocate_nodes(node_count: usize) {
        Self::state().preallocate_nodes(node_count);
    }
    // TODO
    /// Acquires the thread-local node of the current thread, if not already acquired, calling
    /// [`Domain::on_thread_node_acquired`] if so.
    ///
    /// Subsequent loads in the current thread are then wait-free (see the crate documentation).
    fn acquire_thread_node() {
        Self::acquired_thread_node();
    }
    // TODO
    /// Releases the thread-local node of the current thread, if acquired, so another thread can
    /// reuse it.
    fn release_thread_node() {
        drop(Self::replace_thread_node(None));
    }
    // TODO
    /// Replaces the thread-local node of the current thread, returning the previous one, released
    /// when dropped (forgetting it only leaks it).
    ///
    /// If the current thread had no node, and `node` is some, [`Domain::on_thread_node_acquired`]
    /// is called.
    ///
    /// # Panics
    ///
    /// Panics if [`Domain::on_thread_node_acquired`] releases the node.
    fn replace_thread_node(node: Option<DomainNode<Self>>) -> Option<DomainNode<Self>> {
        let storage = Self::thread_node_storage();
        let prev = storage.get_raw();
        let ptr = node.map(DomainNode::into_non_null).or_null();
        // SAFETY: the pointer of a node of the domain, owned by the storage
        unsafe { storage.set_raw(ptr) };
        if prev.is_null() && !ptr.is_null() {
            Self::on_thread_node_acquired();
            assert!(
                !storage.get_raw().is_null(),
                "`Domain::on_thread_node_acquired` should not release the node just acquired"
            );
        }
        // SAFETY: the pointer of the node previously owned by the storage, see `DomainNodeStorage`
        NonNull::new(prev).map(|prev| unsafe { DomainNode::from_non_null(prev) })
    }
    // TODO
    /// Returns the reclamation state of the thread-local node of the current thread, acquiring it
    /// if needed, see [`DeferredReclamation::NodeState`].
    fn get_thread_reclamation_state() -> <Self::Reclamation as DeferredReclamation>::NodeState
    where
        Self::Reclamation: DeferredReclamation,
    {
        // SAFETY: the thread-local node is owned by the current thread
        unsafe { Self::acquired_thread_node().reclamation_state() }
    }
    // TODO
    /// Sets the reclamation state of the thread-local node of the current thread, acquiring it if
    /// needed, see [`DeferredReclamation::NodeState`].
    fn set_thread_reclamation_state(state: <Self::Reclamation as DeferredReclamation>::NodeState)
    where
        Self::Reclamation: DeferredReclamation,
    {
        // SAFETY: the thread-local node is owned by the current thread
        unsafe { Self::acquired_thread_node().set_reclamation_state(state) };
    }
    // TODO
    /// The Arc swapped out of an `Atomic` of the domain, see [`Reclamation::Swapped`].
    type Swapped<A: ArcPtr>: Borrow<A>;
    // TODO
    /// See [`Reclamation::swap_result`].
    ///
    /// # Safety
    ///
    /// See [`Reclamation::swap_result`].
    #[doc(hidden)]
    unsafe fn swap_result<A: ArcPtr>(
        atomic: &Atomic<A, Self>,
        prev_ptr: *mut (),
        new_ptr: *mut (),
    ) -> Self::Swapped<A>;
    /// Attempts to reclaim the retired Arcs of the domain.
    ///
    /// Returns the [`ReclamationResult`], e.g. the number of reclaimed Arcs.
    fn reclaim() -> ReclamationResult
    where
        Self::Reclamation: DeferredReclamation,
    {
        Self::state().reclaim()
    }
    /// Returns whether the domain has some retired Arcs to be reclaimed.
    ///
    /// The reclamation is asked first, see [`DeferredReclamation::has_retired`]; otherwise, the
    /// retired Arcs of the domain are looked up.
    fn has_retired() -> bool
    where
        Self::Reclamation: DeferredReclamation,
    {
        let state = Self::state();
        DeferredReclamation::has_retired::<Self>(&state.reclamation)
            .unwrap_or_else(|| !state.retired_list().is_empty())
    }
    // TODO
    /// Returns the reclamation instance of the domain, e.g. to configure a
    /// `ThresholdReclamation`.
    fn reclamation() -> &'static Self::Reclamation
    where
        Self::Reclamation: DeferredReclamation,
    {
        &Self::state().reclamation
    }
    // TODO
    /// Deallocates the domain's state: its nodes, and with a deferred reclamation, its retired
    /// Arcs, which are reclaimed first, then the reclamation's resources, see
    /// [`DeferredReclamation::deallocate`]. The state stays usable.
    ///
    /// See also [`deallocate_domains`].
    ///
    /// # Safety
    ///
    /// All the domain's nodes must have been released, and no reclamation must be ongoing, nor
    /// start during the call, e.g. by an executor, which must be stopped. No Arc must be retired
    /// in the domain during the call, e.g. by the drop of the executor's waker.
    unsafe fn deallocate() {
        // SAFETY: same contract
        unsafe { Self::state().deallocate() };
    }
}

impl<D: Domain> DomainExt for D {
    type Swapped<A: ArcPtr> = <D::Reclamation as Reclamation>::Swapped<A, D>;
    #[inline(always)]
    unsafe fn swap_result<A: ArcPtr>(
        atomic: &Atomic<A, Self>,
        prev_ptr: *mut (),
        new_ptr: *mut (),
    ) -> Self::Swapped<A> {
        // SAFETY: same function contract
        unsafe { D::Reclamation::swap_result(atomic, prev_ptr, new_ptr) }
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
    // TODO
    /// Returns the domain's thread-local node, if acquired.
    ///
    /// The node must not be used after running user code (e.g. drops), which may release it.
    #[inline(always)]
    fn thread_node() -> Option<DomainNodeRef<Self>> {
        let ptr = NonNull::new(Self::thread_node_storage().get_raw())?;
        // SAFETY: the node of the storage, see `DomainNodeStorage`
        Some(unsafe { DomainNodeRef::from_non_null(ptr) })
    }
    // TODO
    /// Returns the domain's thread-local node, acquired from the domain's state if there is none,
    /// calling [`Domain::on_thread_node_acquired`].
    ///
    /// The node must not be used after running user code (e.g. drops), which may release it.
    #[inline(always)]
    fn acquired_thread_node() -> DomainNodeRef<Self> {
        #[cold]
        fn acquire<D: Domain>() -> DomainNodeRef<D> {
            drop(D::replace_thread_node(Some(D::acquire_node())));
            // SAFETY: `replace_thread_node` checks that `on_thread_node_acquired` didn't release
            // the node
            unsafe { D::thread_node().unwrap_unchecked() }
        }
        Self::thread_node().unwrap_or_else(acquire::<Self>)
    }
}

impl<D: Domain> PrivateDomainExt for D {}

// TODO
/// The synchronization of `Atomic` operations: [`Sequential`], or an [`AsymmetricBarriers`]
/// implementation.
///
/// See crate [documentation](crate#synchronization-and-memory-ordering).
pub trait Synchronization: private::Synchronization {}

impl Synchronization for Sequential {}

impl<B: AsymmetricBarriers> Synchronization for B {}

/// All [`Atomic`] operations are `SeqCst`.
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
/// The reclamation of the Arcs swapped out of `Atomic`s: [`Immediate`], or a
/// [`DeferredReclamation`] implementation.
///
/// See crate [documentation](crate#reclamation).
pub trait Reclamation: private::Reclamation {
    // TODO
    /// The Arc swapped out of an `Atomic` by its writes, e.g. [`Atomic::swap`]: the Arc
    /// itself with [`Immediate`], or a [`Swapped`] retiring it when dropped with a
    /// [`DeferredReclamation`].
    type Swapped<A: ArcPtr, D: Domain<Reclamation = Self>>: Borrow<A>;
    // TODO
    /// Reclaims (with [`Immediate`]) the Arc swapped out of the `Atomic`, or wraps it into a
    /// [`Swapped`] retiring it detached.
    ///
    /// # Safety
    ///
    /// `prev_ptr` must have been swapped out of the `Atomic` for `new_ptr`.
    #[doc(hidden)]
    unsafe fn swap_result<A: ArcPtr, D: Domain<Reclamation = Self>>(
        atomic: &Atomic<A, D>,
        prev_ptr: *mut (),
        new_ptr: *mut (),
    ) -> Self::Swapped<A, D>;
}

impl<const SERIALIZED: bool> Reclamation for Immediate<SERIALIZED> {
    type Swapped<A: ArcPtr, D: Domain<Reclamation = Self>> = A;
    #[inline(always)]
    unsafe fn swap_result<A: ArcPtr, D: Domain<Reclamation = Self>>(
        atomic: &Atomic<A, D>,
        prev_ptr: *mut (),
        new_ptr: *mut (),
    ) -> A {
        // SAFETY: same function contract
        unsafe { atomic.reclaim(prev_ptr, new_ptr) }
    }
}

impl<R: DeferredReclamation> Reclamation for R {
    type Swapped<A: ArcPtr, D: Domain<Reclamation = Self>> = Swapped<A, D>;
    #[inline(always)]
    unsafe fn swap_result<A: ArcPtr, D: Domain<Reclamation = Self>>(
        atomic: &Atomic<A, D>,
        prev_ptr: *mut (),
        new_ptr: *mut (),
    ) -> Swapped<A, D> {
        // SAFETY: same function contract, with a deferred reclamation
        unsafe { Swapped::new(atomic, prev_ptr, new_ptr) }
    }
}

/// The reclamation of a swapped-out Arc is immediate and wait-free.
///
/// Arc's protections are upgraded to an Arc clone by the reclamation, which costs an additional
/// synchronization in the protections' release.
///
/// Each write scans the domain, so with [`AsymmetricBarriers`], it executes a heavy barrier, which
/// slows down the whole program: this combination is a niche, for rare and controlled writes, where
/// the previous Arc must be freed by the write itself (no retired Arc, no reclamation thread), or
/// for non-`'static` Arcs; otherwise, prefer a [`DeferredReclamation`].
// TODO
/// `SERIALIZED` assumes that the writes of each `Atomic` of the domain are serialized — with a
/// mutex, a MPSC task, etc. As each write helps the pending loads of its `Atomic`, serialized
/// writes save a small overhead in the non-critical path of reads, and a larger one in writes on
/// 32-bit platforms. Concurrent writes are still safe with `SERIALIZED`, but can provoke
/// non-monotonic reads, i.e. a subsequent load may observe an older value than a previous load.
///
/// See crate [documentation](crate#serialized-writes).
#[derive(Debug)]
pub struct Immediate<const SERIALIZED: bool = false>;

/// The reclamation of a swapped-out Arc is deferred: it is retired, i.e. pushed to the domain's
/// list, and reclaimed later by [`DomainExt::reclaim`], which fails as long as a protection still
/// exists.
///
/// The protections' release is cheaper than with [`Immediate`], but the stored Arcs must be
/// `'static`, see [`Reclaimable`].
///
/// An instance is stored in the domain's state ([`NEW`](Self::NEW)), and notified of the retired
/// Arcs and of the node allocations, so it can trigger the reclamations, in the retiring thread or e.g. in a
/// background thread, see [`ThresholdReclamation`].
pub trait DeferredReclamation: Sized + Send + Sync + 'static {
    /// The instance stored in the domain's list.
    const NEW: Self;
    // TODO
    /// Whether the [`swap_static`](crate::atomic::Atomic::swap_static) and
    /// [`compare_exchange_static`](crate::atomic::Atomic::compare_exchange_static) writes
    /// keep the reads monotonic, `true` by default. Without them, i.e. with only detached writes,
    /// `false` saves a small overhead in the non-critical path of reads, and a larger one on 32-bit
    /// platforms. `*_static` writes are still safe with `false`, but can provoke non-monotonic
    /// reads, i.e. a subsequent load may observe an older value than a previous load.
    const MONOTONIC_STATIC_WRITES: bool = true;
    // TODO
    /// A state stored in each node of the domain, for its owner, e.g. the state of a reclamation
    /// run by the retiring thread: reset to its default value at each acquisition of the node, and
    /// accessed by copy, as a `Cell`, see [`DomainExt::get_thread_reclamation_state`] and
    /// [`DomainExt::set_thread_reclamation_state`].
    type NodeState: Default + Copy + Send;
    // TODO
    /// Called after the retire of an Arc, e.g. to trigger a reclamation above a threshold, see
    /// [`DomainExt::reclaim`].
    fn on_retire<D: Domain<Reclamation = Self>>(&self);
    // TODO
    /// Called after a reclamation of the domain, with its result, which it may modify, e.g. to
    /// report in [`remaining`](ReclamationResult::remaining) the Arcs still retired in the whole
    /// domain, see [`DomainExt::reclaim`].
    fn on_reclaim<D: Domain<Reclamation = Self>>(&self, _result: &mut ReclamationResult) {}
    // TODO
    /// Returns whether the domain has some retired Arcs, if the reclamation knows it, e.g. by
    /// counting them, see [`DomainExt::has_retired`]; `None` by default, the retired Arcs of the
    /// domain being then looked up.
    fn has_retired<D: Domain<Reclamation = Self>>(&self) -> Option<bool> {
        None
    }
    // TODO
    /// Called last by [`DomainExt::deallocate`], after the reclamation of the retired Arcs and
    /// the deallocation of the nodes, e.g. to free the resources of the reclamation; does nothing
    /// by default.
    ///
    /// The domain stays usable, so must the reclamation.
    ///
    /// # Safety
    ///
    /// Must only be called by [`DomainExt::deallocate`].
    unsafe fn deallocate(&self) {}
}

/// Arcs supported by the reclamation `R`, and thus storable in `Atomic` in a domain using `R`.
///
/// Only a [`DeferredReclamation`] implies a `'static` constraint, as the Arc must be retired if it
/// is still protected after a swap.
// Only required by `Atomic::new`/`none`, as `Atomic` is invariant in its Arc.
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
        /// Whether the `LOADING` payload of a pending load is a generation, or the `Atomic`
        /// address if the writes are serialized, see `Immediate`, or if the `*_static` writes may
        /// be non-monotonic, see `DeferredReclamation::MONOTONIC_STATIC_WRITES`.
        const LOADING_GENERATION: bool;
        const NEW: Self;
        type NodeState: Default + Copy + Send;
        fn on_retire<D: Domain<Reclamation = Self>>(&self) {}
        fn on_reclaim<D: Domain<Reclamation = Self>>(&self, _result: &mut ReclamationResult) {}
        unsafe fn deallocate(&self) {}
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
        // `Atomic::swap_static`; detached reclamations only invalidate them.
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
        #[inline(always)]
        unsafe fn deallocate(&self) {
            // SAFETY: same contract
            unsafe { DeferredReclamation::deallocate(self) };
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

// TODO
/// The storage of the thread-local node of a domain, given by [`Domain::thread_node_storage`].
///
/// It holds at most one node of its [`Domain`](Self::Domain) per thread, as a raw pointer: hazarc
/// reads it at every load with [`get_raw`](Self::get_raw), gives it a node with
/// [`set_raw`](Self::set_raw) when none is acquired, and releases it by setting a null pointer, see
/// [`DomainExt::replace_thread_node`].
/// `Cell<Option<DomainNode<D>>>` implements it, as well as, with the `std` feature, a reference to a
/// std `thread_local!` of it wrapped in a `ManuallyDrop`, so its access has no lazy initialization
/// check (see the [module documentation](self#examples) for its release); a raw thread-local
/// storage, e.g. a pthread key, can implement it directly with `pthread_getspecific` and
/// `pthread_setspecific` over [`DomainNode::into_non_null`], without allocation.
///
/// Releasing the node at the thread's exit is not required: a node never released is just not
/// reused by another thread. A storage may do it, e.g. in the destructor of a pthread key, by
/// dropping [`DomainNode::from_non_null`] of the stored pointer.
///
/// # Safety
///
/// [`get_raw`](Self::get_raw) returns the last pointer given to [`set_raw`](Self::set_raw) on the
/// current thread, or null if none. In particular, the node is never accessible from another
/// thread.
pub unsafe trait DomainNodeStorage {
    // TODO
    /// The domain of the stored node.
    type Domain: Domain;
    // TODO
    /// Returns the pointer of the node of the current thread, or null if none, see the trait's
    /// safety contract.
    fn get_raw(&self) -> *mut ();
    // TODO
    /// Stores the pointer of the node of the current thread, overwriting the previous one without
    /// releasing its node (it is leaked if not taken back before with [`get_raw`](Self::get_raw)).
    ///
    /// hazarc never runs user code while using a node, so a node may be released in a destructor,
    /// e.g. one run at the end of a load.
    ///
    /// # Safety
    ///
    /// `ptr` is null, or comes from [`DomainNode::into_non_null`] of a node of
    /// [`Domain`](Self::Domain), whose ownership is transferred to the storage.
    unsafe fn set_raw(&self, ptr: *mut ());
}

// SAFETY: `Cell` is not `Sync`, so its node is only accessible from the current thread
unsafe impl<D: Domain> DomainNodeStorage for Cell<Option<DomainNode<D>>> {
    type Domain = D;
    #[inline(always)]
    fn get_raw(&self) -> *mut () {
        // SAFETY: `Cell` is not `Sync`, and the reference doesn't escape this expression, during
        // which the cell isn't written
        let node = unsafe { &*self.as_ptr() }.as_ref();
        node.map(|node| node.0.into_non_null()).or_null()
    }
    #[inline(always)]
    unsafe fn set_raw(&self, ptr: *mut ()) {
        // SAFETY: see the method contract
        let node = NonNull::new(ptr).map(|ptr| unsafe { DomainNode::from_non_null(ptr) });
        // TODO
        // The previous node is overwritten without being released
        mem::forget(self.replace(node));
    }
}

// TODO
// `LocalKey::with` panics if the thread-local is destroyed, which can only happen in the
// destructor of another thread-local.
#[cfg(any(feature = "std", loom))]
macro_rules! local_key_node_storage {
    ($local_key:ty) => {
        // SAFETY: the thread-local is per thread, see the `Cell` implementation
        unsafe impl<D: Domain> DomainNodeStorage for &'static $local_key {
            type Domain = D;
            #[inline(always)]
            fn get_raw(&self) -> *mut () {
                self.with(|node| node.get_raw())
            }
            #[inline(always)]
            unsafe fn set_raw(&self, ptr: *mut ()) {
                // SAFETY: see the method contract
                self.with(|storage| unsafe { storage.set_raw(ptr) });
            }
        }
    };
}
#[cfg(feature = "std")]
local_key_node_storage!(std::thread::LocalKey<ManuallyDrop<Cell<Option<DomainNode<D>>>>>);
#[cfg(loom)]
local_key_node_storage!(loom::thread::LocalKey<Cell<Option<DomainNode<D>>>>);

// TODO
/// A node acquired from the domain's state, see [`DomainExt::acquire_node`], released when
/// dropped.
///
/// It is not `Sync`, so it is never used by two threads at the same time. The domain's
/// thread-local node is stored in a [`DomainNodeStorage`].
pub struct DomainNode<D: Domain>(DomainNodeRef<D>);

// SAFETY: the node has no thread affinity, and is only used by a single thread at a time, as
// `DomainNode` is not `Sync`
unsafe impl<D: Domain> Send for DomainNode<D> {}

impl<D: Domain> DomainNode<D> {
    // TODO
    /// Returns the reference of the node, valid while the node is not released.
    #[inline(always)]
    pub(crate) fn node_ref(&self) -> DomainNodeRef<D> {
        self.0
    }

    // TODO
    /// Converts into the pointer of the node, without releasing it.
    pub fn into_non_null(self) -> NonNull<()> {
        ManuallyDrop::new(self).0.into_non_null()
    }

    // TODO
    /// Creates a domain node from a pointer returned by [`into_non_null`](Self::into_non_null).
    ///
    /// # Safety
    ///
    /// The pointer must come from [`into_non_null`](Self::into_non_null) of the same domain, and not have
    /// been converted back since.
    pub unsafe fn from_non_null(ptr: NonNull<()>) -> Self {
        // SAFETY: see the function contract
        Self(unsafe { DomainNodeRef::from_non_null(ptr) })
    }
}

impl<D: Domain> Drop for DomainNode<D> {
    fn drop(&mut self) {
        // SAFETY: the node has been acquired from the domain's state, and not released
        unsafe { self.0.release() };
    }
}

impl<D: Domain> fmt::Debug for DomainNode<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("DomainNode").field(&self.0).finish()
    }
}

// TODO
/// The registered domain states, appended at the end like the nodes, see
/// [`DomainState::register`].
#[cfg(not(loom))]
static DOMAIN_STATES: AtomicPtr<DomainStateLink> = AtomicPtr::new(NULL.cast());
#[cfg(loom)]
loom::lazy_static! {
    static ref DOMAIN_STATES: AtomicPtr<DomainStateLink> = AtomicPtr::new(NULL.cast());
}

// TODO
/// Initial `next` of a [`DomainStateLink`], until its state is registered; as a next state can
/// only be appended to a registered state, a non-null `next` is never flagged.
const UNREGISTERED: *mut DomainStateLink = ptr::without_provenance_mut(0b1);

// TODO
/// The link of a [`DomainState`] in [`DOMAIN_STATES`].
struct DomainStateLink {
    // TODO
    /// The next registered state, [`UNREGISTERED`] until this one is registered.
    next: AtomicPtr<DomainStateLink>,
    vtable: &'static DomainStateVTable,
}

// TODO
/// The type-erased operations of a [`DomainState`].
struct DomainStateVTable {
    type_id: fn() -> TypeId,
    deallocate: unsafe fn(*const DomainStateLink),
}

// TODO
/// Deallocates all the registered domain states, see [`DomainExt::deallocate`].
///
/// # Safety
///
/// Same as [`DomainExt::deallocate`], for every domain.
pub unsafe fn deallocate_domains() {
    // TODO
    // Acquire, as a state may be built at runtime, e.g. leaked from a `Box`, see
    // `DomainState::register`.
    let mut link = DOMAIN_STATES.load(Acquire);
    while link.addr() > UNREGISTERED.addr() {
        // SAFETY: a registered state is static
        let next = unsafe { (*link).next.load(Acquire) };
        // SAFETY: the vtable matches the state; same contract
        unsafe { ((*link).vtable.deallocate)(link) };
        link = next;
    }
}

// TODO
/// The domain's state: the list of its nodes, its retired Arcs and its reclamation.
///
/// A domain must have a single state: it is registered at its first use, which panics if
/// another state of the same domain is already registered.
///
/// See [`module`](self) documentation.
#[repr(C)]
pub struct DomainState<D: Domain> {
    // TODO
    /// First field, so the link's address is the state's one, see [`DomainStateVTable`].
    link: DomainStateLink,
    head: AtomicPtr<DomainNodeInner<D>>,
    // TODO
    /// Number of ongoing synchronized reclamations, which may upgrade protections; only used with
    /// asymmetric barriers and immediate reclamation.
    ongoing_reclamations: AtomicUsize,
    // TODO
    /// List of the retired Arcs.
    retired: RetiredList<D>,
    // TODO
    /// The reclamation instance, notified of the retired Arcs, see [`DeferredReclamation`].
    pub(crate) reclamation: D::Reclamation,
    // TODO
    /// With [`Domain::DEFAULT_DOMAIN`], the vtable of the number of protections per node (null
    /// otherwise), flagged [`PROTECTIONS_FROZEN`] once a node is about to be allocated.
    #[cfg(feature = "default-domain")]
    protections: AtomicPtr<ProtectionsVTable<D>>,
    // TODO
    /// Aligns the state to a cache line, as the ongoing reclamation count and the retired stack
    /// may be accessed a lot in read-write.
    _padding: CachePadded<()>,
    _domain: PhantomData<D>,
}

impl<D: Domain> DomainState<D> {
    const VTABLE: DomainStateVTable = DomainStateVTable {
        type_id: TypeId::of::<D>,
        // SAFETY: the link is the first field of the state (`repr(C)`); same contract as
        // `DomainState::deallocate`
        deallocate: |link| unsafe { (*link.cast::<Self>()).deallocate() },
    };

    /// Constructs a new, empty `DomainState`.
    // TODO
    ///
    /// It must be the only state of the domain, returned by [`Domain::state`]: the first use of a
    /// second state panics.
    #[cfg_attr(loom, const_fn::const_fn(cfg(false)))]
    pub const fn new() -> Self {
        Self {
            link: DomainStateLink {
                next: AtomicPtr::new(UNREGISTERED),
                vtable: &Self::VTABLE,
            },
            head: AtomicPtr::new(NULL.cast()),
            ongoing_reclamations: AtomicUsize::new(0),
            retired: RetiredList::new(),
            reclamation: <D::Reclamation as private::Reclamation>::NEW,
            #[cfg(feature = "default-domain")]
            protections: AtomicPtr::new(if D::DEFAULT_DOMAIN {
                let vtable = ProtectionsVTable::new::<{ DefaultDomain::PROTECTIONS_PER_NODE }>();
                ptr::from_ref(vtable).cast_mut()
            } else {
                NULL.cast()
            }),
            _padding: CachePadded::new(()),
            _domain: PhantomData,
        }
    }

    // TODO
    /// Sets the number of protections per node, see [`Domain::DEFAULT_DOMAIN`].
    ///
    /// # Panics
    ///
    /// Panics if a node has already been allocated.
    #[cfg(feature = "default-domain")]
    pub(crate) fn set_protections_per_node<const N: usize>(&self) {
        assert!(D::DEFAULT_DOMAIN && D::DEFERRED);
        crate::utils::assert_const!(
            N as usize > 0,
            "protections per node must be greater than 0"
        );
        let vtable = ptr::from_ref(ProtectionsVTable::<D>::new::<N>()).cast_mut();
        let error = "the protections per node must be set before the allocation of the first node";
        self.protections.update(Relaxed, Relaxed, |current| {
            assert!(!current.has_flag(PROTECTIONS_FROZEN), "{error}");
            vtable
        });
    }

    // TODO
    /// Freezes the number of protections per node, before the allocation of a node, and returns it.
    ///
    /// Relaxed, as the vtables are static; the freeze happens before the publication of the node.
    fn freeze_protections_per_node(&self) -> usize {
        #[cfg(feature = "default-domain")]
        if D::DEFAULT_DOMAIN {
            // TODO
            // The nodes are allocated with `DefaultDomain`'s number of protections, while the
            // immediate scans use `D::PROTECTIONS_PER_NODE`.
            assert!(
                TypeId::of::<D>() == TypeId::of::<DefaultDomain>(),
                "`DEFAULT_DOMAIN` is reserved to `DefaultDomain`"
            );
            let vtable = self.protections.fetch_or(PROTECTIONS_FROZEN, Relaxed);
            // SAFETY: the vtables are static
            return unsafe { &*vtable.without_flag(PROTECTIONS_FROZEN) }.protections;
        }
        D::PROTECTIONS_PER_NODE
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
        self.ongoing_reclamations.load_acquire() != 0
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

    fn head(&self) -> Option<DomainNodeRef<D>> {
        // TODO
        // Relaxed, as there is nothing to synchronize with the registration
        if self.link.next.load(Relaxed) == UNREGISTERED {
            self.register();
        }
        unsafe { DomainNodeRef::new(self.head.load(SeqCst)) }
    }

    // TODO
    /// Appends the state at the end of [`DOMAIN_STATES`] if not already there (compared by
    /// address, as another thread may have appended it), then clears its `UNREGISTERED` flag.
    ///
    /// Of two states of the same domain, the later appended one always meets the other first, so
    /// it panics before being appended.
    #[cold]
    fn register(&self) {
        let this = ptr::from_ref(&self.link).cast_mut();
        let mut next_ptr: &AtomicPtr<DomainStateLink> = &DOMAIN_STATES;
        let mut next = next_ptr.load(Acquire);
        loop {
            if next.addr() > UNREGISTERED.addr() {
                if next == this {
                    break;
                }
                // SAFETY: a registered state is static
                let link = unsafe { &*next };
                assert_ne!(
                    (link.vtable.type_id)(),
                    TypeId::of::<D>(),
                    "`DomainState` should have a single instance per `Domain`"
                );
                next_ptr = &link.next;
                next = next_ptr.load(Acquire);
                continue;
            }
            // TODO
            // A state may be built at runtime, e.g. leaked from a `Box`, by a thread unrelated to
            // the ones traversing the list: the append is Release, and the traversal loads are
            // Acquire, so the fields of the appended state (its vtable, its next) are observed.
            match next_ptr.compare_exchange(next, this, Release, Acquire) {
                Ok(_) => break,
                Err(n) => next = n,
            }
        }
        // TODO
        // A failure means that a next state has been appended, so this one is registered.
        let _ = (self.link.next).compare_exchange(UNREGISTERED, NULL.cast(), Relaxed, Relaxed);
    }

    pub(crate) fn nodes(&self) -> Nodes<D> {
        Nodes { next: self.head() }
    }

    fn nodes_or_allocate(&self) -> impl Iterator<Item = DomainNodeRef<D>> + '_ {
        struct AllocatedNode<D: Domain>(Option<DomainNodeRef<D>>);
        impl<D: Domain> Drop for AllocatedNode<D> {
            fn drop(&mut self) {
                if let Some(node) = self.0 {
                    unsafe { node.deallocate() }
                }
            }
        }
        let mut node = None::<DomainNodeRef<D>>;
        let mut allocated_node = AllocatedNode(None);
        iter::from_fn(move || {
            // https://github.com/rust-lang/rust/issues/108808#issuecomment-3844459281
            let _ = &allocated_node; // CAPTURE THE FULL STRUCT!
            let node_ptr = node.map_or(&self.head, |n| node_field!(n.next));
            node = node.map_or_else(|| self.head(), |n| n.next());
            if node.is_none() {
                let new_node = (allocated_node.0).get_or_insert_with(|| {
                    DomainNodeRef::<D>::allocate(self.freeze_protections_per_node())
                });
                // TODO
                // SeqCst, so a reclamation traversing the list (with SeqCst loads, or after a
                // SeqCst fence) cannot miss a node, before a protection stored in it, while the load of
                // the protection misses the swap preceding the reclamation; with asymmetric barriers,
                // the light and heavy barriers ensure it.
                let success = if D::ASYMMETRIC_BARRIERS {
                    Release
                } else {
                    SeqCst
                };
                // TODO
                // The `IN_USE` flag of the previous node is kept, a failure on a flag change being
                // retried.
                let mut current = NULL.cast::<DomainNodeInner<D>>();
                node = loop {
                    let new = new_node.as_ptr().set_tag(current.tag());
                    match node_ptr.compare_exchange(current, new, success, Acquire) {
                        Ok(_) => break allocated_node.0.take(),
                        Err(n) if n.without_flag(IN_USE).is_null() => current = n,
                        Err(n) => break unsafe { DomainNodeRef::new(n.without_flag(IN_USE)) },
                    }
                };
            }
            debug_assert!(node.is_some());
            node
        })
    }

    // TODO
    /// Ensures that at least `node_count` nodes are allocated in the list, acquired or not.
    fn preallocate_nodes(&'static self, node_count: usize) {
        for _ in self.nodes_or_allocate().take(node_count) {}
    }

    /// Acquires a node from the list.
    ///
    /// If no node has been reserved or released, a new node is allocated.
    fn acquire_node(&self) -> DomainNodeRef<D> {
        for node in self.nodes_or_allocate() {
            if node.try_acquire() {
                let state = node_field!(node.reclamation_state).get();
                // SAFETY: the node is acquired by the current thread
                unsafe { *state = Default::default() };
                return node;
            }
        }
        unreachable!()
    }

    /// Deallocates the list.
    ///
    /// # Safety
    ///
    /// All list's nodes must have been released, and no reclamation must be ongoing.
    unsafe fn deallocate(&self) {
        // TODO
        // All the nodes being released, the retired Arcs are no longer protected. A retire by their
        // drops acquires a node for the current thread, released before the deallocation.
        if D::DEFERRED {
            while self.reclaim().reclaimed > 0 {}
            D::release_thread_node();
        }
        let mut head = unsafe { DomainNodeRef::<D>::new(self.head.swap(NULL.cast(), SeqCst)) };
        while let Some(node) = head {
            head = node.next();
            unsafe { node.deallocate() };
        }
        // TODO
        // Last, as the reclamation is used above, by the retires of the drops and `on_reclaim`.
        // SAFETY: called by `DomainExt::deallocate`
        unsafe { private::Reclamation::deallocate(&self.reclamation) };
    }

    /// Attempts to reclaim the retired Arcs of the domain.
    ///
    /// Returns the [`ReclamationResult`], e.g. the number of reclaimed Arcs.
    fn reclaim(&self) -> ReclamationResult {
        #[cfg(feature = "default-domain")]
        let mut result = if D::DEFAULT_DOMAIN {
            // TODO
            // Not frozen: no node is allocated, so nothing has been retired, as a retire acquires a
            // node (a stale load only misses a reclamation not synchronized with the retire).
            match (self.protections.load(Relaxed)).strip_flag(PROTECTIONS_FROZEN) {
                // SAFETY: the vtables are static
                Some(vtable) => (unsafe { &*vtable }.reclaim)(&self.retired),
                None => ReclamationResult::default(),
            }
        } else {
            self.retired.reclaim(D::PROTECTIONS_PER_NODE)
        };
        #[cfg(not(feature = "default-domain"))]
        let mut result = self.retired.reclaim(D::PROTECTIONS_PER_NODE);
        private::Reclamation::on_reclaim::<D>(&self.reclamation, &mut result);
        result
    }
}

impl<D: Domain> Default for DomainState<D> {
    fn default() -> Self {
        Self::new()
    }
}

impl<D: Domain> fmt::Debug for DomainState<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DomainState")
            .field("domain", &core::any::type_name::<D>())
            .field(
                "nodes",
                &fmt::from_fn(|f| f.debug_list().entries(self.nodes()).finish()),
            )
            .finish()
    }
}

// TODO
#[cfg(feature = "default-domain")]
/// Flag of [`DomainState`]'s protections: the number of protections per node is frozen.
const PROTECTIONS_FROZEN: usize = 0b1;

// TODO
/// A number of protections per node set at runtime, see [`Domain::DEFAULT_DOMAIN`].
#[cfg(feature = "default-domain")]
struct ProtectionsVTable<D: Domain> {
    protections: usize,
    // TODO
    /// [`RetiredList::reclaim`] with a constant number of protections.
    reclaim: fn(&RetiredList<D>) -> ReclamationResult,
}

#[cfg(feature = "default-domain")]
impl<D: Domain> ProtectionsVTable<D> {
    // TODO
    /// The vtable is promoted to a static.
    const fn new<const N: usize>() -> &'static Self {
        &Self {
            protections: N,
            reclaim: |retired| retired.reclaim(N),
        }
    }
}

// TODO
/// Iterator over the nodes of a list.
pub(crate) struct Nodes<D: Domain> {
    next: Option<DomainNodeRef<D>>,
}

impl<D: Domain> Iterator for Nodes<D> {
    type Item = DomainNodeRef<D>;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.next?;
        self.next = node.next();
        Some(node)
    }
}

struct DomainNodeInner<D: Domain> {
    // TODO
    /// The next node of the list, flagged [`IN_USE`] while the node is acquired.
    next: AtomicPtr<DomainNodeInner<D>>,
    // TODO
    /// The number of [`GenerationGuard`]s of the node, preventing its reacquiring after a
    /// generation overflow.
    #[cfg(any(not(target_pointer_width = "64"), hazarc_test_generation_wrap))]
    generation_guards: AtomicUsize,
    atomic_addr_slot: AtomicUsize,
    /// Read on slot accesses and written on deallocation, so loom detects slot accesses that
    /// don't happen before the deallocation.
    #[cfg(loom)]
    alive: loom::cell::Cell<()>,
    // Next `LOADING` generation (ABA counter)
    next_loading_generation: Cell<usize>,
    // Wrapping around the protections per node
    next_slot_idx: Cell<usize>,
    // TODO
    /// The number of protections per node, only read with [`Domain::DEFAULT_DOMAIN`].
    #[cfg(feature = "default-domain")]
    protections: usize,
    // TODO
    /// The state of the reclamation for the owner, reset at each acquisition, see
    /// [`DeferredReclamation::NodeState`].
    reclamation_state: UnsafeCell<<D::Reclamation as private::Reclamation>::NodeState>,
    // TODO
    /// Ring of the Arcs retired by the owner, with a deferred reclamation, flagged with
    /// [`ACQUIRED`] by a reclamation, or [`NON_EMPTY`], see [`RetiredRing`].
    retired_ring: AtomicPtr<RetiredRingHeader>,
    // TODO
    // The transient slot, the clone slot, then the round-robin slots are stored at the end of
    // DomainNodeInner
}

/// A static reference to a domain's node.
///
/// It is guaranteed that `size_of::<Option<DomainNodeRef<D>>>() == size_of::<usize>()`.
///
/// See [`module`](self) documentation.
pub struct DomainNodeRef<D: Domain> {
    node: NonNull<DomainNodeInner<D>>,
    _domain: PhantomData<D>,
}

impl<D: Domain> Clone for DomainNodeRef<D> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<D: Domain> Copy for DomainNodeRef<D> {}

impl<D: Domain> PartialEq for DomainNodeRef<D> {
    fn eq(&self, other: &Self) -> bool {
        self.node == other.node
    }
}

impl<D: Domain> Eq for DomainNodeRef<D> {}

impl<D: Domain> DomainNodeRef<D> {
    unsafe fn new(ptr: *const DomainNodeInner<D>) -> Option<Self> {
        Some(Self {
            node: NonNull::new(ptr.cast_mut())?,
            _domain: PhantomData,
        })
    }

    /// Converts the node reference to a raw pointer.
    pub fn into_non_null(self) -> NonNull<()> {
        self.node.cast()
    }

    /// Reconstructs a node reference from a raw pointer.
    ///
    /// # Safety
    ///
    /// The pointer must have been obtained from [`into_non_null`](Self::into_non_null).
    pub unsafe fn from_non_null(ptr: NonNull<()>) -> Self {
        Self {
            node: ptr.cast(),
            _domain: PhantomData,
        }
    }

    // TODO
    /// Number of words per slot: the slot's `AtomicPtr`, followed by its releasing flag with
    /// asymmetric barriers and immediate reclamation.
    const SLOT_WORDS: usize = if D::RELEASING_FLAG { 2 } else { 1 };

    // TODO
    /// Index of the transient slot.
    const TRANSIENT_SLOT_IDX: usize = 0;

    // TODO
    /// Index of the clone slot.
    const CLONE_SLOT_IDX: usize = 1;

    // TODO
    /// Index of the first round-robin slot.
    const ROUND_ROBIN_SLOTS_IDX: usize = 2;

    /// Returns the node allocation layout, and the offset of its slots.
    #[inline(always)]
    fn layout(protections: usize) -> (Layout, usize) {
        let slot_words = (Self::ROUND_ROBIN_SLOTS_IDX.checked_add(protections))
            .and_then(|slots| slots.checked_mul(Self::SLOT_WORDS))
            .unwrap();
        let (layout, slots_offset) = Layout::new::<DomainNodeInner<D>>()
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
        debug_assert!(idx < Self::ROUND_ROBIN_SLOTS_IDX + self.protections());
        #[cfg(loom)]
        node_field!(self.alive).get();
        // TODO
        // The offset doesn't depend on the number of slots
        let (_, slots_offset) = Self::layout(0);
        // SAFETY: the slots are in bounds of the node allocation
        let slots = unsafe { self.node.cast::<u8>().add(slots_offset) }.cast::<AtomicPtr<()>>();
        SlotRef {
            // SAFETY: the index is in bounds of the node allocation
            ptr: unsafe { slots.add(idx * Self::SLOT_WORDS) },
            _domain: PhantomData,
        }
    }

    fn allocate(protections: usize) -> DomainNodeRef<D> {
        let (layout, _) = Self::layout(protections);
        // SAFETY: layout has non-zero size
        let ptr = unsafe { alloc_zeroed(layout) }.cast();
        let node = DomainNodeRef {
            node: NonNull::new(ptr).unwrap_or_else(|| handle_alloc_error(layout)),
            _domain: PhantomData,
        };
        // SAFETY: the node is allocated
        #[cfg(feature = "default-domain")]
        unsafe {
            addr_of_mut!((*node.as_ptr()).protections).write(protections);
        }
        // loom atomics have an internal state, so they cannot be zero-initialized
        #[cfg(loom)]
        unsafe {
            let ptr = node.as_ptr();
            addr_of_mut!((*ptr).next).write(AtomicPtr::new(NULL.cast()));
            #[cfg(any(not(target_pointer_width = "64"), hazarc_test_generation_wrap))]
            addr_of_mut!((*ptr).generation_guards).write(AtomicUsize::new(0));
            addr_of_mut!((*ptr).atomic_addr_slot).write(AtomicUsize::new(0));
            addr_of_mut!((*ptr).retired_ring).write(AtomicPtr::new(NULL.cast()));
            addr_of_mut!((*ptr).alive).write(loom::cell::Cell::new(()));
            for i in 0..Self::ROUND_ROBIN_SLOTS_IDX + protections {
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
        // load `self.next` to avoid data race
        debug_assert!(!node_field!(self.next).load(SeqCst).has_flag(IN_USE));
        debug_assert!(self
            .slots(self.protections())
            .all(|s| s.load(Relaxed).is_null()));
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
        #[cfg(loom)]
        unsafe {
            let ptr = self.as_ptr();
            ptr::drop_in_place(addr_of_mut!((*ptr).next));
            #[cfg(any(not(target_pointer_width = "64"), hazarc_test_generation_wrap))]
            ptr::drop_in_place(addr_of_mut!((*ptr).generation_guards));
            ptr::drop_in_place(addr_of_mut!((*ptr).atomic_addr_slot));
            ptr::drop_in_place(addr_of_mut!((*ptr).retired_ring));
            for i in 0..Self::ROUND_ROBIN_SLOTS_IDX + self.protections() {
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
        let (layout, _) = Self::layout(self.protections());
        unsafe { dealloc(self.as_ptr().cast(), layout) }
    }

    fn try_acquire(self) -> bool {
        let next_ptr = node_field!(self.next);
        let mut next = next_ptr.load(Relaxed);
        loop {
            if next.has_flag(IN_USE) {
                return false;
            }
            // TODO
            // Acquire for `next_slot` synchronization, and for the release of the previous owner,
            // see below; a failure without the flag is a node appended after this one, retried.
            match next_ptr.compare_exchange(next, next.with_flag(IN_USE), SeqCst, Relaxed) {
                Ok(_) => break,
                Err(current) => next = current,
            }
        }
        // TODO
        // After a generation overflow (the generation is not reset by a release, so only an
        // overflowed node, or a new one, has a null generation), a reclamation holding a
        // `GenerationGuard` of the node may still identify or help a `LOADING` value of the
        // previous owner, which the new owner could write again for another load: the node is
        // released again. The RMWs on `generation_guards` are totally ordered: either this one
        // observes the guard, or the one of `GenerationGuard::new` reads this one, Release (the
        // release of the previous owner happening before this acquiring), so the identification
        // of the reclamation happens after the release; Acquire, so a guard dropped (Release)
        // before this one happens before the use of the node (formally needed, as the model allows
        // load buffering despite the control dependency).
        #[cfg(any(not(target_pointer_width = "64"), hazarc_test_generation_wrap))]
        if D::LOADING_GENERATION
            && self.next_loading_generation().get() == 0
            && node_field!(self.generation_guards)
                .fetch_add(0, core::sync::atomic::Ordering::AcqRel)
                != 0
        {
            // SAFETY: the node has been acquired above
            unsafe { self.release() };
            return false;
        }
        true
    }

    unsafe fn release(self) {
        let next_ptr = node_field!(self.next);
        let mut next = next_ptr.load(Relaxed);
        // TODO
        // Release for `next_slot` synchronization, SeqCst for `deallocate` synchronization; a
        // failure is a node appended after this one, retried (no `AtomicPtr::fetch_and` in 1.65).
        while let Err(current) =
            next_ptr.compare_exchange(next, next.without_flag(IN_USE), SeqCst, Relaxed)
        {
            next = current;
        }
    }

    fn as_ptr(self) -> *mut DomainNodeInner<D> {
        self.node.as_ptr()
    }

    fn next(self) -> Option<DomainNodeRef<D>> {
        // TODO
        // SeqCst, see `DomainState::nodes_or_allocate`; with asymmetric barriers or without
        // `SEQ_CST_LOAD_IS_FREE`, the heavy barrier or the SeqCst fence executed before the
        // reclamation's scan ensures it.
        let ordering = if D::ASYMMETRIC_BARRIERS || !SEQ_CST_LOAD_IS_FREE {
            Acquire
        } else {
            SeqCst
        };
        #[allow(unused_unsafe)]
        unsafe {
            Self::new(node_field!(self.next).load(ordering).without_flag(IN_USE))
        }
    }

    // TODO
    /// Returns the number of protections of the node, see [`Domain::DEFAULT_DOMAIN`].
    #[inline(always)]
    pub(crate) fn protections(self) -> usize {
        #[cfg(feature = "default-domain")]
        if D::DEFAULT_DOMAIN {
            return *node_field!(self.protections);
        }
        D::PROTECTIONS_PER_NODE
    }

    // TODO
    /// Returns all the slots: the transient slot, the clone slot, then the round-robin slots.
    ///
    /// `protections` must be the node's number of protections, passed by the scans as a constant,
    /// so the slot traversal is unrolled and vectorized.
    #[inline(always)]
    pub(crate) fn slots(self, protections: usize) -> impl Iterator<Item = SlotRef<D>> + Clone {
        debug_assert_eq!(protections, self.protections());
        (0..Self::ROUND_ROBIN_SLOTS_IDX + protections).map(move |idx| self.slot(idx))
    }

    // TODO
    /// Returns the round-robin slots.
    #[inline(always)]
    pub(crate) fn round_robin_slots(self) -> impl Iterator<Item = SlotRef<D>> + Clone {
        (Self::ROUND_ROBIN_SLOTS_IDX..Self::ROUND_ROBIN_SLOTS_IDX + self.protections())
            .map(move |idx| self.slot(idx))
    }

    /// Returns the next slot in round-robin order.
    #[inline(always)]
    pub(crate) fn next_slot(self) -> SlotRef<D> {
        assert!(D::PROTECTIONS_PER_NODE > 0);
        let slot_idx = match D::PROTECTIONS_PER_NODE {
            #[cfg(feature = "default-domain")]
            1 if !D::DEFAULT_DOMAIN => 0,
            #[cfg(not(feature = "default-domain"))]
            1 => 0,
            _ => node_field!(self.next_slot_idx).get(),
        };
        // TODO
        // SAFETY: the index is always wrapped around the node's protections, so the addition cannot
        // overflow to the transient or clone slot, which is all the compiler needs to know.
        unsafe { hint::assert_unchecked(slot_idx < usize::MAX - Self::ROUND_ROBIN_SLOTS_IDX) };
        self.slot(Self::ROUND_ROBIN_SLOTS_IDX + slot_idx)
    }

    /// Sets the next slot in round-robin order after the given one.
    ///
    /// # Safety
    // TODO
    /// `slot` must be one of the node's round-robin slots, and `protections` the node's number of
    /// protections, see [`Self::protections`] (read with the slot index on the load path).
    #[inline(always)]
    pub(crate) unsafe fn set_next_slot_after(self, slot: SlotRef<D>, protections: usize) {
        // SAFETY: same function contract
        let start_slot = self.slot(Self::ROUND_ROBIN_SLOTS_IDX);
        let slot_idx = unsafe { slot.ptr.offset_from_unsigned(start_slot.ptr) / Self::SLOT_WORDS };
        let use_modulo = D::PROTECTIONS_PER_NODE.is_power_of_two();
        #[cfg(feature = "default-domain")]
        let use_modulo = use_modulo & !D::DEFAULT_DOMAIN;
        if D::PROTECTIONS_PER_NODE > 1 {
            node_field!(self.next_slot_idx).set(if use_modulo {
                (slot_idx + 1) % protections
            } else if slot_idx + 1 == protections {
                0
            } else {
                slot_idx + 1
            });
        }
    }

    // TODO
    /// Returns the transient slot, see [`Atomic::load_transient`](crate::Atomic::load_transient).
    #[inline(always)]
    pub(crate) fn transient_slot(self) -> SlotRef<D> {
        self.slot(Self::TRANSIENT_SLOT_IDX)
    }

    // TODO
    /// Returns the clone slot, always free at the start of a load, used by the loads converted to
    /// an owned Arc before returning.
    #[inline(always)]
    pub(crate) fn clone_slot(self) -> SlotRef<D> {
        self.slot(Self::CLONE_SLOT_IDX)
    }

    node_field_getter!(atomic_addr_slot: AtomicUsize);
    node_field_getter!(next_loading_generation: Cell<usize>);
    node_field_getter!(retired_ring: AtomicPtr<RetiredRingHeader>);

    // TODO
    /// Returns the state of the domain's reclamation stored in the node, see
    /// [`DeferredReclamation::NodeState`].
    ///
    /// # Safety
    ///
    /// The node must be owned by the current thread (acquired and not released).
    unsafe fn reclamation_state(self) -> <D::Reclamation as DeferredReclamation>::NodeState
    where
        D::Reclamation: DeferredReclamation,
    {
        // SAFETY: same contract; the types are the same, see the blanket `private::Reclamation`
        #[allow(unused_unsafe)]
        unsafe {
            *node_field!(self.reclamation_state).get().cast()
        }
    }

    // TODO
    /// Sets the state of the domain's reclamation stored in the node, see
    /// [`DeferredReclamation::NodeState`].
    ///
    /// # Safety
    ///
    /// The node must be owned by the current thread (acquired and not released).
    unsafe fn set_reclamation_state(self, state: <D::Reclamation as DeferredReclamation>::NodeState)
    where
        D::Reclamation: DeferredReclamation,
    {
        // SAFETY: same contract; the types are the same, see the blanket `private::Reclamation`
        #[allow(unused_unsafe)]
        unsafe {
            *node_field!(self.reclamation_state).get().cast() = state;
        }
    }

    // TODO
    /// Returns whether the node's ring has retired Arcs to reclaim; only without owner nor
    /// reclamation, e.g. at the list's deallocation, see [`RetiredRingHeader::is_empty`].
    fn has_retired(self) -> bool {
        let ring = (self.retired_ring().load(Relaxed)).without_flag(ACQUIRED | NON_EMPTY);
        // SAFETY: the ring is not freed without owner nor reclamation
        unsafe { ring.as_ref() }.map_or(false, |ring| !ring.is_empty())
    }
}

impl<D: Domain> fmt::Debug for DomainNodeRef<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut f = f.debug_struct("DomainNodeRef");
        f.field("domain", &core::any::type_name::<D>()).field(
            "in_use",
            &node_field!(self.next).load(Relaxed).has_flag(IN_USE),
        );
        #[cfg(any(not(target_pointer_width = "64"), hazarc_test_generation_wrap))]
        f.field(
            "generation_guards",
            &node_field!(self.generation_guards).load(Relaxed),
        );
        f.field("transient_slot", &self.transient_slot())
            .field("clone_slot", &self.clone_slot())
            .field(
                "slots",
                &fmt::from_fn(|f| f.debug_list().entries(self.round_robin_slots()).finish()),
            )
            .finish_non_exhaustive()
    }
}

// TODO
/// A guard preventing the reacquiring of a node after a generation overflow, held by a reclamation
/// from before the identification of a pending load of the node until its help, as a slot could
/// otherwise hold the same `LOADING` value for another load. A no-op without loading generations
/// on 32-bit.
pub(crate) struct GenerationGuard<D: Domain> {
    #[cfg(any(not(target_pointer_width = "64"), hazarc_test_generation_wrap))]
    node: DomainNodeRef<D>,
    _domain: PhantomData<D>,
}

impl<D: Domain> GenerationGuard<D> {
    // TODO
    /// Creates a guard for the node.
    ///
    /// After a generation overflow, the node is released, and its reacquiring is refused while it
    /// has a guard, see `DomainNodeRef::try_acquire`. The RMWs on `generation_guards` being
    /// totally ordered, either the acquirer observes this one, or this one reads the acquirer's,
    /// Acquire, so the following reads of the node happen after the release of its previous owner.
    #[inline(always)]
    pub(crate) fn new(node: DomainNodeRef<D>) -> Self {
        #[cfg(any(not(target_pointer_width = "64"), hazarc_test_generation_wrap))]
        if D::LOADING_GENERATION {
            let guards = node_field!(node.generation_guards).fetch_add(1, Acquire);
            abort_before_overflow!(guards, "too many concurrent reclamations");
        }
        let _ = node;
        Self {
            #[cfg(any(not(target_pointer_width = "64"), hazarc_test_generation_wrap))]
            node,
            _domain: PhantomData,
        }
    }
}

impl<D: Domain> Drop for GenerationGuard<D> {
    #[inline(always)]
    fn drop(&mut self) {
        #[cfg(any(not(target_pointer_width = "64"), hazarc_test_generation_wrap))]
        if D::LOADING_GENERATION {
            // TODO
            // Release, so an acquirer reading no guard observes the help or invalidation CAS done
            // with it.
            let node = self.node;
            node_field!(node.generation_guards).fetch_sub(1, Release);
        }
    }
}

// TODO
/// A reference to a slot, dereferencing to its tagged pointer.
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

impl<D> PartialEq for SlotRef<D> {
    fn eq(&self, other: &Self) -> bool {
        self.ptr == other.ptr
    }
}

impl<D> Eq for SlotRef<D> {}

impl<D: Domain> SlotRef<D> {
    #[inline(always)]
    pub(crate) fn releasing(&self) -> &AtomicBool {
        assert!(D::RELEASING_FLAG, "no releasing flag");
        unsafe { self.ptr.add(1).cast::<AtomicBool>().as_ref() }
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

/// SeqCst loads are plain loads on x86, but not on other architectures (e.g. `ldar` on ARMv8,
/// `hwsync` on POWER).
pub(crate) const SEQ_CST_LOAD_IS_FREE: bool =
    cfg!(any(target_arch = "x86", target_arch = "x86_64"));

/// Default domain with 32 protections per node (see
/// [`set_protections_per_node`](Self::set_protections_per_node)), [`Membarrier`]
/// synchronization and [`ThresholdReclamation`]: the retired Arcs are reclaimed in the retiring
/// thread, or by an executor, see
/// [`DelegatedReclamation::set_executor`].
#[cfg(feature = "default-domain")]
#[derive(Debug)]
pub struct DefaultDomain;

#[cfg(feature = "default-domain")]
impl Domain for DefaultDomain {
    const DEFAULT_DOMAIN: bool = true;
    const PROTECTIONS_PER_NODE: usize = DefaultDomain::PROTECTIONS_PER_NODE;
    type Synchronization = Membarrier;
    type Reclamation = ThresholdReclamation;
    #[cfg(not(loom))]
    type NodeStorage = &'static std::thread::LocalKey<ManuallyDrop<Cell<Option<DomainNode<Self>>>>>;
    #[cfg(loom)]
    type NodeStorage = &'static loom::thread::LocalKey<Cell<Option<DomainNode<Self>>>>;

    #[inline(always)]
    fn state() -> &'static DomainState<Self> {
        #[cfg(not(loom))]
        static STATE: DomainState<DefaultDomain> = DomainState::new();
        #[cfg(loom)]
        loom::lazy_static! {
            static ref STATE: DomainState<DefaultDomain> = DomainState::new();
        }
        &STATE
    }

    // TODO
    /// A const thread-local without destructor, so its access has no lazy initialization check,
    /// released by the destructor of a second thread-local, see `on_thread_node_acquired`.
    #[inline(always)]
    fn thread_node_storage() -> Self::NodeStorage {
        #[cfg(not(loom))]
        std::thread_local! {
            static NODE: ManuallyDrop<Cell<Option<DomainNode<DefaultDomain>>>> =
                const { ManuallyDrop::new(Cell::new(None)) };
        }
        // TODO
        // loom makes all thread-locals inaccessible before dropping them, so a single thread-local
        // releases the node in its destructor.
        #[cfg(loom)]
        loom::thread_local! {
            static NODE: Cell<Option<DomainNode<DefaultDomain>>> = Cell::new(None);
        }
        &NODE
    }

    // TODO
    /// Registers the release of the thread-local node at the thread's exit, through the destructor
    /// of a thread-local, registered at its first access.
    fn on_thread_node_acquired() {
        #[cfg(not(loom))]
        {
            std::thread_local! {
                static GUARD: crate::msrv::mem::DropGuard<(), fn(())> =
                    const { crate::msrv::mem::DropGuard::new((), |_| DefaultDomain::release_thread_node()) };
            }
            GUARD.try_with(|_| ()).ok();
        }
    }
}

#[cfg(feature = "default-domain")]
impl DefaultDomain {
    // TODO
    /// The default number of protections per node, see [`Domain::PROTECTIONS_PER_NODE`]; an
    /// inherent constant, so it can be a const generic argument in generic code.
    pub const PROTECTIONS_PER_NODE: usize = 32;

    // TODO
    /// Sets the number of protections per node,
    /// [`PROTECTIONS_PER_NODE`](Self::PROTECTIONS_PER_NODE) by default, e.g. from a configuration
    /// read at the program's start.
    ///
    /// A reclamation is compiled for each number set, so its scan keeps a constant number of slots.
    ///
    /// `N` must be greater than 0, otherwise the call fails to compile.
    ///
    /// # Panics
    ///
    /// Panics if a node of the domain has already been allocated, e.g. by a load.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use hazarc::DefaultDomain;
    /// # use std::{panic::catch_unwind, sync::Arc};
    /// # use hazarc::{domain::DomainExt, Atomic};
    ///
    /// fn main() {
    ///     // Before any use of the domain
    ///     DefaultDomain::set_protections_per_node::<64>();
    ///     /* ... */
    ///     # DefaultDomain::set_protections_per_node::<1>();
    ///     # let atomic = Atomic::<Arc<usize>>::new(Arc::new(0));
    ///     # let (protected, _cloned) = (atomic.load(), atomic.load());
    ///     # assert!(catch_unwind(|| DefaultDomain::set_protections_per_node::<2>()).is_err());
    ///     # atomic.store(Arc::new(1));
    ///     # assert_eq!(DefaultDomain::reclaim().reclaimed, 0);
    ///     # drop(protected);
    ///     # assert_eq!(DefaultDomain::reclaim().reclaimed, 1);
    /// }
    /// ```
    pub fn set_protections_per_node<const N: usize>() {
        Self::state().set_protections_per_node::<N>();
    }
}

// TODO
/// Declares a test domain `$name`, with 2 slots, `Sequential` synchronization, immediate
/// reclamation, and a thread-local node in a `thread_local!` with a destructor.
#[cfg(all(test, feature = "std", not(loom)))]
macro_rules! test_domain {
    ($name:ident) => {
        #[derive(Debug)]
        struct $name;
        const _: () = {
            use core::{cell::Cell, mem::ManuallyDrop};

            use crate::domain::*;
            impl Domain for $name {
                const PROTECTIONS_PER_NODE: usize = 2;
                type Synchronization = Sequential;
                type Reclamation = Immediate;
                type NodeStorage =
                    &'static std::thread::LocalKey<ManuallyDrop<Cell<Option<DomainNode<Self>>>>>;
                fn state() -> &'static DomainState<Self> {
                    static STATE: DomainState<$name> = DomainState::new();
                    &STATE
                }
                fn thread_node_storage() -> Self::NodeStorage {
                    std::thread_local! {
                        static NODE: ManuallyDrop<Cell<Option<DomainNode<$name>>>> =
                            const { ManuallyDrop::new(Cell::new(None)) };
                    }
                    &NODE
                }
                fn on_thread_node_acquired() {
                    std::thread_local! {
                        static GUARD: crate::msrv::mem::DropGuard<(), fn(())> =
                            crate::msrv::mem::DropGuard::new((), |_| $name::release_thread_node());
                    }
                    GUARD.try_with(|_| ()).ok();
                }
            }
        };
    };
}
#[cfg(all(test, feature = "std", not(loom)))]
pub(crate) use test_domain;

#[cfg(all(test, feature = "std", not(loom)))]
mod tests {
    use crate::domain::{Domain, DomainState};

    #[test]
    fn node_reuse() {
        test_domain!(TestDomain);
        let list = TestDomain::state();
        let node1 = list.acquire_node();
        unsafe { node1.release() };
        let node2 = list.acquire_node();
        let node3 = list.acquire_node();
        assert_eq!(node2.into_non_null(), node1.into_non_null());
        assert_ne!(node3.into_non_null(), node1.into_non_null());
        unsafe { node2.release() };
        unsafe { node3.release() };
    }

    #[test]
    fn preallocate_nodes() {
        test_domain!(TestDomain);
        let list = TestDomain::state();
        let node = list.acquire_node();
        // The acquired node is counted in the preallocated ones
        list.preallocate_nodes(4);
        assert_eq!(list.nodes().count(), 4);
        unsafe { node.release() };
    }

    #[test]
    fn deallocation() {
        test_domain!(TestDomain);
        let list = TestDomain::state();
        let node = list.acquire_node();
        unsafe { node.release() };
        assert_eq!(list.nodes().count(), 1);
        unsafe { list.deallocate() };
        assert_eq!(list.nodes().count(), 0);
    }

    #[test]
    #[should_panic]
    fn single_state_per_domain() {
        test_domain!(TestDomain);
        static OTHER: DomainState<TestDomain> = DomainState::new();
        std::thread::scope(|s| {
            s.spawn(|| TestDomain::state().preallocate_nodes(1));
            s.spawn(|| OTHER.preallocate_nodes(1));
        });
    }
}

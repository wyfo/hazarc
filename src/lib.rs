// TODO
//! A wait-free [`AtomicArc`] optimized for read-intensive use cases.
//!
//! # Examples
//!
//! ```ignore
//! use hazarc::AtomicArc;
//!
//! struct Config {/* ... */}
//!
//! fn update_config(shared_cfg: &AtomicArc<Config> /* ... */) {
//!     shared_cfg.store(/* ... */);
//! }
//!
//! fn task(shared_cfg: &AtomicArc<Config>) {
//!     loop {
//!         let cfg = shared_cfg.load();
//!         /* ... */
//!     }
//! }
//! ```
//!
//! `AtomicArc::load` is already very fast, but `Cache::load` is blazingly fast.
//!
//! ```ignore
//! use std::sync::Arc;
//!
//! use hazarc::AtomicArc;
//!
//! struct Config {/* ... */}
//!
//! fn update_config(shared_cfg: &AtomicArc<Config> /* ... */) {
//!     shared_cfg.store(/* ... */);
//! }
//!
//! fn spawn_task(shared_cfg: Arc<AtomicArc<Config>>) {
//!     thread::spawn(move || {
//!         let mut cache = hazarc::Cache::new(shared_cfg);
//!         loop {
//!             let cfg = cache.load();
//!             /* ... */
//!         }
//!     });
//! }
//! ```
//!
//! With custom domains, it can be used in a `no_std` environment.
//!
//! ```ignore
//! #![no_std]
//! extern crate alloc;
//!
//! use alloc::sync::Arc;
//!
//! use hazarc::{
//!     domain::{Domain, DomainExt, DomainState, Immediate, Sequential},
//!     pthread::{PthreadKey, PthreadKeyCreated},
//!     AtomicArc,
//! };
//!
//! struct NoStdDomain;
//! impl Domain for NoStdDomain {
//!     const BORROW_SLOT_COUNT: usize = 2;
//!     type Synchronization = Sequential;
//!     type Reclamation = Immediate;
//!     type NodeStorage = PthreadKeyCreated<Self>;
//!     fn state() -> &'static DomainState<Self> {
//!         static STATE: DomainState<NoStdDomain> = DomainState::new();
//!         &STATE
//!     }
//!     fn thread_node_storage() -> Self::NodeStorage {
//!         static KEY: PthreadKey<NoStdDomain> = PthreadKey::new();
//!         KEY.create()
//!     }
//! }
//! fn register_domain_cleanup() {
//!     extern "C" fn deallocate_domain() {
//!         unsafe { NoStdDomain::deallocate() };
//!     }
//!     unsafe { libc::atexit(deallocate_domain) };
//! }
//!
//! struct Config {/* ... */}
//!
//! fn update_config(shared_cfg: &AtomicArc<Config, NoStdDomain> /* ... */) {
//!     shared_cfg.store(/* ... */);
//! }
//!
//! fn task(shared_cfg: &AtomicArc<Config, NoStdDomain>) {
//!     loop {
//!         let cfg = shared_cfg.load();
//!         /* ... */
//!     }
//! }
//! ```
//!
//! # Features
//!
//! - `default-domain` *(enabled by default)*: provides a default domain parameter to [`AtomicArc`]
//!   using standard thread-local storage.
// TODO
//! - `std`: implements [`DomainNodeStorage`](domain::DomainNodeStorage) for std thread-locals.
//! - `membarrier`: enables `domain::Membarrier` synchronization, using process-wide memory barriers
//!   (Linux, Android, FreeBSD, Windows and Apple platforms only; on ARM, only AArch64).
//! - `pthread-domain`: enables the `pthread` module, a thread-local node storage for `no_std`
//!   environments using POSIX pthread thread-local storage (Unix only).
//! - `serde`: enables `serde` support.
//! - `triomphe`: enables [`triomphe::Arc`](https://docs.rs/triomphe/latest/triomphe/struct.Arc.html) and [`triomphe::ThinArc`](https://docs.rs/triomphe/latest/triomphe/struct.ThinArc.html) support.
// TODO
//! # Serialized writes
//!
//! With [`Immediate`](domain::Immediate) reclamation, each write helps the pending loads of its
//! `AtomicArc`. `Immediate<true>` assumes that the writes of each `AtomicArc` of the domain are
//! serialized — with a mutex, a MPSC task, etc. It removes a small overhead from the non-critical
//! path of reads, and a larger one from writes on 32-bit platforms. Concurrent writes are still
//! safe with `Immediate<true>`, but can provoke non-monotonic reads, i.e. a subsequent load may
//! observe an older value than a previous load.
//!
//! # Synchronization and memory ordering
//!
//! The ordering of `AtomicArc` operations depends on the domain's [`Synchronization`]:
//! - [`Sequential`]: all operations are [`SeqCst`], non-x86 architectures also emit a `SeqCst`
//!   fence in reclamation.
//! - [`AsymmetricBarriers`] implementations, e.g. `Membarrier` with `membarrier` feature: loads
//!   are [`Acquire`], preceded by a [light barrier], and swaps are [`AcqRel`], followed by a
//!   [heavy barrier] in reclamation. The barriers make it possible to use `AtomicArc` in a Dekker
//!   algorithm. However, loads and swaps are not part of the `SeqCst` total order, so independent
//!   reads of independent writes (IRIW) may observe the writes in different orders.
//!
//! With a [`DeferredReclamation`], the heavy barrier is executed by the deferred reclamation, not
//! by the write, so writes with asymmetric barriers have no Dekker semantics with the loads (only
//! release/acquire remains); [`Sequential`] domains keep it.
//!
//! [`Synchronization`]: domain::Domain::Synchronization
//! [`Sequential`]: domain::Sequential
//! [`AsymmetricBarriers`]: domain::AsymmetricBarriers
//! [light barrier]: domain::AsymmetricBarriers::light_barrier
//! [heavy barrier]: domain::AsymmetricBarriers::heavy_barrier
//! [`SeqCst`]: core::sync::atomic::Ordering::SeqCst
//! [`Acquire`]: core::sync::atomic::Ordering::Acquire
//! [`AcqRel`]: core::sync::atomic::Ordering::AcqRel
//!
//! # Reclamation
//!
//! The Arc swapped out of an `AtomicArc` may still be borrowed by previous loads. Its reclamation
//! depends on the domain's [`Reclamation`]:
//! - [`Immediate`] (the default): the reclamation is wait-free and always succeeds, as it
//!   transfers the ownership of the Arc to its borrows, so it is dropped by the last of them.
//! - a [`DeferredReclamation`]: the swapped-out Arc is retired, i.e. pushed into the domain's
//!   retired Arcs to be dropped by a later reclamation, which fails if it is still borrowed.
//!   `store` retires it, and [`swap`] returns a [`Swapped`] retiring it when dropped. The borrows'
//!   release is cheaper, and borrows never drop Arcs. However, the Arcs must be `'static`.
//!
//! The writes return the swapped-out Arc as [`DomainExt::Swapped`], i.e. the Arc itself with
//! [`Immediate`], or a [`Swapped`] with a [`DeferredReclamation`], both implementing
//! [`Borrow`](core::borrow::Borrow) of the Arc.
// TODO
//!
//! Retired Arcs are reclaimed according to the [`DeferredReclamation`]: above a threshold of
//! retired Arcs, in the retiring thread or by a background task, with [`ThresholdReclamation`] (the reclamation of
//! the default domain), or as implemented by a custom one, e.g. only explicitly with
//! [`DomainExt::reclaim`]. The ones still borrowed stay retired until a further
//! reclamation, so a long-lived borrow delays their drop, and they accumulate if there is no
//! reclamation.
//!
//! The reclamation of retired Arcs is batched, which means a single `SeqCst` fence/heavy barrier
//! is executed, and the [domain's scan](crate#swaps-and-reclamation) is also shared for all the
//! Arcs.
//!
//! [`Reclamation`]: domain::Reclamation
//! [`Immediate`]: domain::Immediate
//! [`DeferredReclamation`]: domain::DeferredReclamation
//! [`ThresholdReclamation`]: domain::ThresholdReclamation
//! [`swap`]: atomic::AtomicArcPtr::swap
//! [`Swapped`]: atomic::Swapped
//! [`DomainExt::Swapped`]: domain::DomainExt::Swapped
//! [`DomainExt::reclaim`]: domain::DomainExt::reclaim
//!
//! # Wait-freedom
//!
//! ### Load
//!
//! #### Thread-local access
//!
//! [`AtomicArc::load`] relies on a domain's thread-local node which is lazily allocated and
//! inserted in the domain's global list on first access. As a consequence, the first
//! `AtomicArc::load` for a given domain may not be wait-free.
//!
//! It is however possible to [acquire the thread-local node] explicitly, with
//! `D::acquire_thread_node()`, before using `AtomicArc`, making all subsequent accesses
//! wait-free. Another solution is to pre-allocate the number of nodes required by the program.
//! In that case, insertion into the domain's global list is bounded by the number of allocated
//! nodes, and thread-local accesses are wait-free.
//!
//! #### Detached reclamation
//!
//! With a [`DeferredReclamation`], the Arcs swapped out by [`swap`] (and the other writes) are
//! retired detached from their `AtomicArc`: their reclamation invalidates the pending loads of the
//! `AtomicArc`, which are then retried. So `AtomicArc::load` is no longer wait-free, unless all the
//! writes of the `AtomicArc` use [`AtomicArcPtr::swap_static`](atomic::AtomicArcPtr::swap_static)
//! or [`AtomicArcPtr::compare_exchange_static`](atomic::AtomicArcPtr::compare_exchange_static),
//! whose reclamations help the pending loads.
//!
//! ### Arc deallocation
//!
//! In case of a concurrent swap, a loaded [`ArcBorrow`] might contain the last reference to the
//! underlying Arc, which is thus deallocated on drop (with immediate reclamation). In some edge
//! cases, an Arc can also be deallocated during `AtomicArc::load`.
//!
//! Those deallocations are not part of the algorithm itself, which only drop the [`ArcPtr`]
//! instances.
//!
//! #### Non-serialized writes on 32-bit platforms
//!
//! Non-serialized writes require handling the ABA problem with a generation counter, which can
//! overflow on 32-bit platforms. On overflow, the thread-local node has to be released, and
//! subsequent `AtomicArc::load` call may allocate a new node. As a consequence, wait-freedom is
//! only guaranteed for at least 2^31 consecutive loads.
//!
//! ### Swap and reclamation
//!
//! The reclamation of a swapped-out Arc scans the whole domain's global list, executing a bounded
//! number of atomic operations on each node. If the number of nodes is bounded as well — which
//! should be the case most of the time — then the whole operation is wait-free.
//!
//! If there are concurrent swaps on the same `AtomicArc`, they may execute `AtomicArc::load`
//! internally, with the same consequences on wait-freedom.
//!
//! Retiring an Arc, which a write does with deferred reclamation, writes it in the ring of the
//! thread-local node, allocated at the first retire with a capacity of 8; a ring of twice the
//! capacity is allocated when it is full.
//!
//! [acquire the thread-local node]: domain::DomainExt::acquire_thread_node
//! [`ArcPtr`]: arc::ArcPtr
#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs)]
#![no_std]
extern crate alloc;
#[cfg(any(
    feature = "std",
    feature = "membarrier",
    feature = "thread-executor",
    feature = "tokio-executor",
    test
))]
extern crate std;

pub mod arc;
pub mod atomic;
mod cache;
pub mod domain;
mod executor;
mod loom;
#[cfg(feature = "membarrier")]
mod membarrier;
#[cfg(all(feature = "pthread-domain", unix))]
pub mod pthread;
mod reclamation;
mod threshold_reclamation;
#[cfg(all(hazarc_assume_membarrier, not(feature = "membarrier")))]
compile_error!("`hazarc_assume_membarrier` cfg requires `membarrier` feature");
mod msrv;
#[cfg(feature = "serde")]
mod serde;
mod utils;

#[cfg(feature = "default-domain")]
pub use domain::DefaultDomain;

/// Alias for `AtomicArcPtr<Arc<T>>`
#[cfg(target_has_atomic = "ptr")]
#[cfg(feature = "default-domain")]
#[cfg_attr(docsrs, doc(cfg(all())))]
pub type AtomicArc<T, D = DefaultDomain> = atomic::AtomicArcPtr<alloc::sync::Arc<T>, D>;
/// Alias for `AtomicArcPtr<Arc<T>>`
#[cfg(target_has_atomic = "ptr")]
#[cfg(not(feature = "default-domain"))]
pub type AtomicArc<T, D> = atomic::AtomicArcPtr<alloc::sync::Arc<T>, D>;
/// Alias for `AtomicArcPtr<Option<Arc<T>>>`
#[cfg(target_has_atomic = "ptr")]
#[cfg(feature = "default-domain")]
#[cfg_attr(docsrs, doc(cfg(all())))]
pub type AtomicOptionArc<T, D = DefaultDomain> =
    atomic::AtomicArcPtr<Option<alloc::sync::Arc<T>>, D>;
/// Alias for `AtomicArcPtr<Option<Arc<T>>>`
#[cfg(target_has_atomic = "ptr")]
#[cfg(not(feature = "default-domain"))]
pub type AtomicOptionArc<T, D> = atomic::AtomicArcPtr<Option<alloc::sync::Arc<T>>, D>;
/// Alias for `ArcPtrBorrow<Arc<T>>`
#[cfg(target_has_atomic = "ptr")]
#[cfg(feature = "default-domain")]
#[cfg_attr(docsrs, doc(cfg(all())))]
pub type ArcBorrow<T, D = DefaultDomain> = atomic::ArcPtrBorrow<alloc::sync::Arc<T>, D>;
/// Alias for `ArcPtrBorrow<Arc<T>>`
#[cfg(target_has_atomic = "ptr")]
#[cfg(not(feature = "default-domain"))]
pub type ArcBorrow<T, D> = atomic::ArcPtrBorrow<alloc::sync::Arc<T>, D>;

pub use cache::*;

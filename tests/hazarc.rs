use std::{
    any::TypeId, borrow::Borrow, cell::Cell as StdCell, mem::ManuallyDrop, ptr, sync::Arc as StdArc,
};

#[cfg(all(feature = "membarrier", not(miri), not(loom)))]
use hazarc::domain::Membarrier as TestBarriers;
use hazarc::{
    arc::ArcPtr,
    atomic::{Atomic, Guard},
    domain::{Domain, DomainExt, DomainNode, DomainState, Immediate, Reclaimable},
};
use rstest::rstest;

use crate::loom::{disable_reserved_nodes, model, thread, Arc, Cell, ModelDomain};

mod loom;

// TODO
/// Declares the domain `TestDomain`, whose thread-local node is a thread-local with a destructor;
/// under loom, [`model`] installs in it the node reserved for each spawned thread.
macro_rules! test_domain {
    ($slots:literal, $synchronization:ty, $reclamation:ty) => {
        #[derive(Debug)]
        struct TestDomain;
        impl Domain for TestDomain {
            const PROTECTIONS_PER_NODE: usize = $slots;
            type Synchronization = $synchronization;
            type Reclamation = $reclamation;
            fn state() -> &'static DomainState<Self> {
                #[cfg(not(loom))]
                static STATE: DomainState<TestDomain> = DomainState::new();
                #[cfg(loom)]
                ::loom::lazy_static! {
                    static ref STATE: DomainState<TestDomain> = DomainState::new();
                }
                &STATE
            }
            #[cfg(not(loom))]
            type NodeStorage =
                &'static std::thread::LocalKey<ManuallyDrop<StdCell<Option<DomainNode<Self>>>>>;
            #[cfg(loom)]
            type NodeStorage = &'static ::loom::thread::LocalKey<StdCell<Option<DomainNode<Self>>>>;
            fn thread_node_storage() -> Self::NodeStorage {
                #[cfg(not(loom))]
                std::thread_local! {
                    static NODE: ManuallyDrop<StdCell<Option<DomainNode<TestDomain>>>> =
                        const { ManuallyDrop::new(StdCell::new(None)) };
                }
                // TODO
                // loom makes all thread-locals inaccessible before dropping them, so the node is
                // released by its own destructor.
                #[cfg(loom)]
                ::loom::thread_local! {
                    static NODE: StdCell<Option<DomainNode<TestDomain>>> = StdCell::new(None);
                }
                &NODE
            }
            fn on_thread_node_acquired() {
                #[cfg(not(loom))]
                {
                    std::thread_local! {
                        static GUARD: std::mem::DropGuard<(), fn(())> =
                            std::mem::DropGuard::new((), |_| TestDomain::release_thread_node());
                    }
                    GUARD.try_with(|_| ()).ok();
                }
            }
        }
    };
}

// TODO
/// Implements [`ModelDomain`] with immediate reclamation.
macro_rules! immediate_model_domain {
    ($domain:ident) => {
        impl crate::loom::ModelDomain for $domain {
            fn store_static<A: ArcPtr + Send + Sync + 'static>(
                _atomic: StdArc<Atomic<A, Self>>,
                _arc: A,
            ) {
                unreachable!("`retire_static` is skipped with immediate reclamation")
            }

            fn reclaim() -> usize {
                0
            }

            fn has_retired() -> bool {
                false
            }
        }
    };
}

// TODO
/// Implements [`ModelDomain`] with deferred reclamation: every write reclaims afterwards, so the
/// tests reclaim while the other threads run.
macro_rules! deferred_model_domain {
    ($domain:ident) => {
        impl crate::loom::ModelDomain for $domain {
            fn store_static<A: ArcPtr + Send + Sync + 'static>(
                atomic: StdArc<Atomic<A, Self>>,
                arc: A,
            ) {
                drop(Atomic::swap_static(atomic, arc));
            }

            fn reclaim() -> usize {
                <Self as DomainExt>::reclaim().reclaimed
            }

            fn has_retired() -> bool {
                <Self as DomainExt>::has_retired()
            }
        }
    };
}

// TODO
/// Creates isolated domains per tests, using deferred reclamation.
macro_rules! d {
    ($slots:literal) => {{
        test_domain!($slots, hazarc::domain::Sequential, crate::TestReclamation);
        deferred_model_domain!(TestDomain);
        TestDomain
    }};
}

// TODO
/// Deferred reclamation without automatic reclamation: the tests reclaim explicitly.
// TODO: test `DeferredReclamation::MONOTONIC_STATIC_WRITES = false` (the `Atomic` address as
// `LOADING` payload with a deferred reclamation), e.g. with a `TestReclamation<const M: bool>`
// and `d!`/`dm!(n, ..)` cases, as `di!`/`dim!(n, serialized)`.
// TODO: test the drop of an `AcquiredRing` whose ring has been replaced by its owner (the entries
// not taken pushed to the remaining Arcs, tagged as requiring a synchronized reclamation): a
// reclamation acquiring a ring while its owner fills it (more retires than its capacity).
struct TestReclamation;

impl hazarc::domain::DeferredReclamation for TestReclamation {
    const NEW: Self = TestReclamation;
    type NodeState = ();
    fn on_retire<D: Domain<Reclamation = Self>>(&self) {}
}

#[cfg(not(all(feature = "membarrier", not(miri), not(loom))))]
struct TestBarriers;

// SAFETY: two `fence(SeqCst)` synchronize
#[cfg(not(all(feature = "membarrier", not(miri), not(loom))))]
unsafe impl hazarc::domain::AsymmetricBarriers for TestBarriers {
    fn light_barrier() {
        crate::loom::fence(std::sync::atomic::Ordering::SeqCst);
    }
    fn heavy_barrier() {
        crate::loom::fence(std::sync::atomic::Ordering::SeqCst);
    }
}

// TODO
/// Creates isolated domains per tests, using asymmetric barriers ([`TestBarriers`]) and
/// deferred reclamation.
macro_rules! dm {
    ($slots:literal) => {{
        test_domain!($slots, crate::TestBarriers, crate::TestReclamation);
        deferred_model_domain!(TestDomain);
        TestDomain
    }};
}

// TODO
/// Creates isolated domains per tests, using immediate reclamation, with serialized writes with a
/// trailing `serialized`.
macro_rules! di {
    ($slots:literal) => {
        di!($slots, false)
    };
    ($slots:literal, serialized) => {
        di!($slots, true)
    };
    ($slots:literal, $serialized:literal) => {{
        test_domain!(
            $slots,
            hazarc::domain::Sequential,
            hazarc::domain::Immediate<$serialized>
        );
        immediate_model_domain!(TestDomain);
        TestDomain
    }};
}

// TODO
/// Creates isolated domains per tests, using asymmetric barriers ([`TestBarriers`]) and
/// immediate reclamation, with serialized writes with a trailing `serialized`.
macro_rules! dim {
    ($slots:literal) => {
        dim!($slots, false)
    };
    ($slots:literal, serialized) => {
        dim!($slots, true)
    };
    ($slots:literal, $serialized:literal) => {{
        test_domain!(
            $slots,
            crate::TestBarriers,
            hazarc::domain::Immediate<$serialized>
        );
        immediate_model_domain!(TestDomain);
        TestDomain
    }};
}

// TODO
/// Returns from the test if the domain uses immediate reclamation and at least one of the flags is
/// set: the flags select deferred-only behaviors, e.g. `retire_static`, as
/// `Atomic::swap_static` doesn't exist with immediate reclamation (it would only store), see
/// [`ArcAtomicExt::store2`], or a reclamation, which does nothing.
macro_rules! skip_unsupported_immediate {
    ($domain:ty $(, $flag:expr)* $(,)?) => {
        let reclamation = TypeId::of::<<$domain as Domain>::Reclamation>();
        if (false $(|| $flag)*)
            && [TypeId::of::<Immediate>(), TypeId::of::<Immediate<true>>()].contains(&reclamation)
        {
            return;
        }
    };
}

// TODO
/// Extension of an `Atomic` shared through a `std::sync::Arc`, not modeled by loom, as
/// `Atomic::swap_static` requires a `'static` `StableAtomicRef`: the reference count of a
/// modeled Arc would only add interleavings.
trait ArcAtomicExt<A> {
    // TODO
    /// Stores the Arc, with `Atomic::swap_static` if `retire_static` (deferred reclamation
    /// only, see [`skip_unsupported_immediate!`]), otherwise with `Atomic::store`; the
    /// previous one must be reclaimed afterwards, e.g. by [`ScopeExt::spawn_reclaimed`].
    fn store2(&self, new_arc: A, retire_static: bool);
}

impl<A: ArcPtr + Send + Sync + 'static, D: ModelDomain> ArcAtomicExt<A> for StdArc<Atomic<A, D>> {
    fn store2(&self, new_arc: A, retire_static: bool) {
        if retire_static {
            D::store_static(self.clone(), new_arc);
        } else {
            (**self).store(new_arc);
        }
    }
}

// TODO
/// Extension of `thread::Scope`, implemented on its reference (`std::thread::Scope::spawn` takes
/// `&'scope self`).
trait ScopeExt<'scope> {
    // TODO
    /// Spawns a thread reclaiming the retired Arcs of `D` at the end of `f`, see
    /// [`ModelDomain::reclaim`].
    fn spawn_reclaimed<D: ModelDomain, T: Send + 'scope>(
        self,
        f: impl FnOnce() -> T + Send + 'scope,
    ) -> thread::ScopedJoinHandle<'scope, T>;
}

impl<'scope, 'env> ScopeExt<'scope> for &'scope thread::Scope<'scope, 'env> {
    fn spawn_reclaimed<D: ModelDomain, T: Send + 'scope>(
        self,
        f: impl FnOnce() -> T + Send + 'scope,
    ) -> thread::ScopedJoinHandle<'scope, T> {
        self.spawn(move || {
            let result = f();
            D::reclaim();
            result
        })
    }
}

#[rstest]
fn is_outdated<D: ModelDomain<Reclamation = Immediate>>(#[values(di!(0))] _domain: D)
where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let atomic = Atomic::<Arc<usize>, D>::new(Arc::new(0));
        let guard = atomic.load();
        assert!(!guard.is_outdated(&atomic));
        let old = atomic.swap(Arc::new(1));
        assert!(guard.is_outdated(&atomic));
        atomic.store(old);
        assert!(!guard.is_outdated(&atomic));
        drop(guard);
    });
}

// TODO
/// Without reserved nodes, a load allocates its node concurrently with a store: the retire of a
/// deferred store allocates the writer's node too, and the scan (of an immediate store, or of the
/// reclamation) traverses the list while a node is appended.
#[rstest]
fn concurrent_node_allocation<D: ModelDomain>(#[values(d!(1), dm!(1), di!(1), dim!(1))] _domain: D)
where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    disable_reserved_nodes();
    model::<D>(|| {
        let check_guard = |b: &usize| assert!([0, 1].contains(b));
        let atomic = Atomic::<Arc<usize>, D>::new(Arc::new(0));
        thread::scope(|s| {
            s.spawn(|| check_guard(&atomic.load()));
            s.spawn_reclaimed::<D, _>(|| atomic.store(Arc::new(1)));
        });
    });
}

#[rstest]
fn concurrent_loads<D: ModelDomain>(
    #[values(
        d!(1), dm!(1), di!(1), dim!(1), di!(1, serialized), dim!(1, serialized),
    )]
    _domain: D,
    #[values(false, true)] retire_static: bool,
    #[values(false, true)] reclaim_between_store: bool,
) where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    skip_unsupported_immediate!(D, retire_static, reclaim_between_store);
    model::<D>(move || {
        let check_guard = |b: &usize| assert!([0, 1, 2].contains(b));
        let atomic = StdArc::new(Atomic::<Arc<usize>, D>::new(Arc::new(0)));
        thread::scope(|s| {
            s.spawn(|| check_guard(&atomic.load()));
            s.spawn(|| check_guard(&atomic.load()));
            s.spawn_reclaimed::<D, _>(|| {
                atomic.store2(Arc::new(1), retire_static);
                if reclaim_between_store {
                    D::reclaim();
                }
                atomic.store2(Arc::new(2), retire_static);
            });
        });
    });
}

#[rstest]
fn concurrent_loads_other_atomic<D: ModelDomain>(
    #[values(
        d!(0), d!(1), d!(8), dm!(0), dm!(1), dm!(8), di!(0), di!(1), di!(8), dim!(0), dim!(1),
        dim!(8),
    )]
    _domain: D,
) where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let check_guard = |b: &_| assert!([0, 1].contains(b));
        let atomic = Atomic::<Arc<usize>, D>::new(Arc::new(0));
        let other = Atomic::<Arc<usize>, D>::new(Arc::new(42));
        thread::scope(|s| {
            s.spawn(|| {
                let guard1 = atomic.load();
                let other_guard = other.load();
                let guard2 = atomic.load();
                check_guard(&guard1);
                assert_eq!(**other_guard, 42);
                check_guard(&guard2);
            });
            s.spawn_reclaimed::<D, _>(|| atomic.store(Arc::new(1)));
        });
    });
}

#[rstest]
fn store_same_arc<D: ModelDomain>(
    #[values(
        d!(0), d!(1), d!(8), dm!(0), dm!(1), dm!(8), di!(0), di!(1), di!(8), dim!(0), dim!(1),
        dim!(8),
    )]
    _domain: D,
) where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let check_guard = |b: &_| assert!([0, 1].contains(b));
        let arc = Arc::new(0);
        let atomic = Atomic::<Arc<usize>, D>::new(arc.clone());
        thread::scope(|s| {
            s.spawn(|| {
                let guard = atomic.load();
                check_guard(&guard);
                check_guard(&atomic.load());
            });
            s.spawn_reclaimed::<D, _>(|| atomic.store(arc.clone()));
            s.spawn_reclaimed::<D, _>(|| atomic.store(Arc::new(1)));
        });
        drop(atomic);
        // TODO
        // The Arc may have been retired with deferred reclamation
        D::reclaim();
        assert!(!D::has_retired(), "retired Arcs still protected");
        assert_eq!(Arc::strong_count(&arc), 1);
    });
}

// TODO
/// With deferred reclamation, `Atomic::store` retires the previous Arc, which is reclaimed once
/// no longer protected.
#[rstest]
fn retire_deferred_arc_clones<D: ModelDomain>(#[values(d!(1), dm!(1))] _domain: D)
where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    model::<D>(move || {
        let arc = Arc::new(0usize);
        let atomic1 = Atomic::<_, D>::new(arc.clone());
        let atomic2 = Atomic::<_, D>::new(arc.clone());
        let guard = atomic1.load();
        // TODO
        // The same Arc retired twice, in two batches
        atomic1.store(Arc::new(1));
        atomic2.store(Arc::new(2));
        assert_eq!(Arc::strong_count(&arc), 3);
        assert_eq!(D::reclaim(), 0);
        drop(guard);
        assert_eq!(D::reclaim(), 2);
        assert_eq!(Arc::strong_count(&arc), 1);
        // TODO
        // The previous Arc of the first store is not protected, unlike the second one
        atomic1.store(arc.clone());
        let guard = atomic1.load();
        atomic1.store(Arc::new(3));
        assert_eq!(D::reclaim(), 1);
        drop(guard);
        assert_eq!(D::reclaim(), 1);
        assert_eq!(Arc::strong_count(&arc), 1);
    });
}

#[rstest]
fn concurrent_swaps<D: ModelDomain>(
    #[values(
        d!(0), d!(1), d!(8), dm!(0), dm!(1), dm!(8), di!(0), di!(1), di!(8), dim!(0), dim!(1),
        dim!(8),
        // Out of the contract of serialized writes, but still sound (non-monotonic).
        di!(1, serialized), dim!(1, serialized),
    )]
    _domain: D,
) where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let check_guard = |b: &_| assert!([0, 1, 2].contains(b));
        let atomic = Atomic::<Arc<usize>, D>::new(Arc::new(0));
        thread::scope(|s| {
            s.spawn_reclaimed::<D, _>(|| {
                let swapped = atomic.swap(Arc::new(1));
                let swapped = swapped.borrow();
                assert!(**swapped == 0 || **swapped == 2);
            });
            s.spawn_reclaimed::<D, _>(|| {
                let swapped = atomic.swap(Arc::new(2));
                let swapped = swapped.borrow();
                assert!(**swapped == 0 || **swapped == 1);
            });
            s.spawn(|| {
                let guard = atomic.load();
                check_guard(&guard);
                check_guard(&atomic.load());
                check_guard(&atomic.load());
            });
        });
    });
}

#[rstest]
fn concurrent_swaps_option<D: ModelDomain>(
    #[values(
        d!(0), d!(1), d!(8), dm!(0), dm!(1), dm!(8), di!(0), di!(1), di!(8), dim!(0), dim!(1),
        dim!(8),
    )]
    _domain: D,
) where
    Option<Arc<usize>>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let check_guard = |b: &Option<Guard<Arc<_>, _>>| {
            assert!([Some(0), Some(1), None].contains(&b.as_ref().map(|b| ***b)));
        };
        let atomic = Atomic::<Option<Arc<usize>>, D>::new(Some(Arc::new(0)));
        thread::scope(|s| {
            s.spawn_reclaimed::<D, _>(|| {
                let swapped = atomic.swap(Some(Arc::new(1)));
                let swapped = swapped.borrow();
                assert!(swapped.as_deref() == Some(&0) || swapped.is_none());
            });
            s.spawn_reclaimed::<D, _>(|| {
                let swapped = atomic.swap(None);
                let swapped = swapped.borrow();
                assert!(swapped.as_deref() == Some(&1) || swapped.as_deref() == Some(&0));
            });
            s.spawn(|| {
                let guard = atomic.load_opt();
                check_guard(&guard);
                check_guard(&atomic.load_opt());
                check_guard(&atomic.load_opt());
            });
        });
    });
}

#[rstest]
fn drop_atomic_with_active_guard<D: ModelDomain>(
    #[values(d!(1), dm!(1), di!(1), dim!(1))] _domain: D,
) where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let atomic = Atomic::<Arc<usize>, D>::new(Arc::new(0));
        let guard = atomic.load();
        drop(atomic);
        drop(guard);
    });
}

#[rstest]
fn drop_guard_in_another_thread<D: ModelDomain>(
    #[values(d!(1), dm!(1), di!(1), dim!(1))] _domain: D,
) where
    Option<Arc<usize>>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let atomic = Atomic::<Option<Arc<usize>>, D>::new(Some(Arc::new(0)));
        thread::scope(|s| {
            let guard = s.spawn(|| atomic.load());
            s.spawn_reclaimed::<D, _>(|| atomic.store(None));
            drop(guard.join().unwrap());
        });
    });
}

/// A read-only cell written on drop, to check that protection happens before drop.
struct WriteOnDrop(Cell<usize>);
// SAFETY: the cell is only written in the destructor
unsafe impl Sync for WriteOnDrop {}
impl WriteOnDrop {
    fn new() -> Self {
        Self(Cell::new(0))
    }
    fn read(&self) -> usize {
        self.0.get()
    }
}
impl Drop for WriteOnDrop {
    fn drop(&mut self) {
        self.0.set(usize::MAX);
    }
}

/// The use of a protection must happen before the drop of the swapped Arc by the writer.
#[rstest]
fn protection_happens_before_drop<D: ModelDomain>(
    #[values(
        d!(1), dm!(1), di!(1), dim!(1),
    )]
    _domain: D,
    #[values(false, true)] retire_static: bool,
) where
    Arc<WriteOnDrop>: Reclaimable<D::Reclamation>,
{
    skip_unsupported_immediate!(D, retire_static);
    model::<D>(move || {
        let atomic = StdArc::new(Atomic::<Arc<WriteOnDrop>, D>::new(Arc::new(
            WriteOnDrop::new(),
        )));
        thread::scope(|s| {
            s.spawn(|| assert_eq!(atomic.load().read(), 0));
            s.spawn_reclaimed::<D, _>(|| {
                atomic.store2(Arc::new(WriteOnDrop::new()), retire_static);
            });
        });
    });
}

// TODO
/// A reclamation of Arcs retired by another thread must happen after the uses of their protections,
/// including the ones released after its scan.
///
/// The scan may read a stale `LOADING` value in the slot of a slow-path load which has since
/// completed, used its protection and released it; the invalidation of the pending load (the Arcs
/// being retired detached) then fails its compare-exchange on the released slot, after the final
/// fence of the scan, so it must synchronize with that release before the retired Arcs are dropped
/// (the drop writes the cell read through the protection).
///
/// The first store allocates the ring, flagged, so the second one takes the path storing `tail`.
#[rstest]
fn protection_released_after_scan_happens_before_drop<D: ModelDomain>(
    #[values(d!(1), dm!(1))] _domain: D,
) where
    Arc<WriteOnDrop>: Reclaimable<D::Reclamation>,
{
    model::<D>(move || {
        let atomic = Atomic::<Arc<WriteOnDrop>, D>::new(Arc::new(WriteOnDrop::new()));
        thread::scope(|s| {
            s.spawn(|| {
                atomic.store(Arc::new(WriteOnDrop::new()));
                atomic.store(Arc::new(WriteOnDrop::new()));
            });
            s.spawn(D::reclaim);
            s.spawn(|| assert_eq!(atomic.load().read(), 0));
        });
    });
}

#[rstest]
fn reuse_slot_dropped_in_another_thread<D: ModelDomain>(
    #[values(d!(1), d!(8), dm!(1), dm!(8), di!(1), di!(8), dim!(1), dim!(8))] _domain: D,
) where
    Arc<WriteOnDrop>: Reclaimable<D::Reclamation>,
{
    // TODO
    // The node released by the main thread is reused by a spawned one
    disable_reserved_nodes();
    model::<D>(|| {
        // TODO
        // Allocated before the threads, which still acquire and release them
        D::preallocate_nodes(3);
        let atomic = Atomic::<Arc<WriteOnDrop>, D>::new(Arc::new(WriteOnDrop::new()));
        let guard = atomic.load();
        // Wrap the round-robin around, so the next load reuses the slot of `protection`
        for _ in 1..D::PROTECTIONS_PER_NODE {
            drop(atomic.load());
        }
        // The node is reused by the next loading thread
        D::release_thread_node();
        thread::scope(|s| {
            s.spawn(move || drop(guard));
            s.spawn(|| {
                let guard = atomic.load();
                atomic.store(Arc::new(WriteOnDrop::new()));
                D::reclaim();
                assert_eq!(guard.read(), 0);
            });
        });
    });
}

#[cfg(not(loom))] // loom doesn't support the spin loops used to force the interleaving
#[rstest]
fn reused_slot_protection_happens_before_drop<D: ModelDomain>(
    #[values(d!(1), dm!(1), di!(1), dim!(1))] _domain: D,
) where
    Arc<WriteOnDrop>: Reclaimable<D::Reclamation>,
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    let atomic = Atomic::<Arc<WriteOnDrop>, D>::new(Arc::new(WriteOnDrop::new()));
    let other = Atomic::<Arc<usize>, D>::new(Arc::new(0));
    let guard = atomic.load();
    // The node is reused by the next loading thread
    D::release_thread_node();
    // Relaxed flags, so the threads are ordered without being synchronized
    let wait = |flag: &AtomicBool| {
        while !flag.load(Relaxed) {
            thread::yield_now();
        }
    };
    let (dropped, reused) = (AtomicBool::new(false), AtomicBool::new(false));
    thread::scope(|s| {
        s.spawn(|| {
            assert_eq!(guard.read(), 0);
            drop(guard);
            dropped.store(true, Relaxed);
        });
        s.spawn(|| {
            wait(&dropped);
            // Reuses the slot of the dropped protection
            drop(other.load());
            reused.store(true, Relaxed);
        });
        s.spawn_reclaimed::<D, _>(|| {
            wait(&reused);
            // TODO
            // store must be done in a separate thread, otherwise its fence(Acquire) would
            // synchronize with the protection release loaded with Relaxed. With deferred reclamation,
            // the reclamation must happen in this thread too, otherwise the drop only happens at
            // the end of the scope, obviously after the protection.
            atomic.store(Arc::new(WriteOnDrop::new()));
        });
    });
}

// TODO
/// The drop of an `Atomic` concurrent with the drop of a protection of its Arc, in another thread
/// than the one which loaded it.
#[rstest]
fn drop_atomic_concurrent_guard_drop<D: ModelDomain>(
    #[values(d!(1), dm!(1), di!(1), dim!(1))] _domain: D,
) where
    Arc<WriteOnDrop>: Reclaimable<D::Reclamation>,
{
    // TODO
    // The node released by the main thread is reused by a spawned one
    disable_reserved_nodes();
    model::<D>(|| {
        // TODO
        // Allocated before the threads, which still acquire and release them
        D::preallocate_nodes(3);
        let atomic = Atomic::<Arc<WriteOnDrop>, D>::new(Arc::new(WriteOnDrop::new()));
        let guard = atomic.load();
        D::release_thread_node();
        thread::scope(|s| {
            s.spawn(move || drop(atomic));
            s.spawn(move || {
                assert_eq!(guard.read(), 0);
                drop(guard);
            });
        });
    });
}

#[rstest]
fn seq_cst_ordering<D: ModelDomain>(#[values(d!(1), di!(1))] _domain: D)
where
    Option<Arc<()>>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let x = Atomic::<Option<Arc<()>>, D>::new(None);
        let y = Atomic::<Option<Arc<()>>, D>::new(None);
        thread::scope(|s| {
            let a = s.spawn(|| {
                x.store(Some(Arc::new(())));
                y.load_opt()
            });
            let b = s.spawn(|| {
                y.store(Some(Arc::new(())));
                x.load_opt()
            });
            assert!(a.join().unwrap().is_some() || b.join().unwrap().is_some());
        });
    });
}

#[rstest]
fn fetch_and_add<D: ModelDomain>(
    #[values(
        d!(0), d!(1), d!(8), dm!(0), dm!(1), dm!(8), di!(0), di!(1), di!(8), dim!(0), dim!(1),
        dim!(8),
    )]
    _domain: D,
) where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let atomic = Atomic::<Arc<usize>, D>::new(Arc::new(0));
        thread::scope(|s| {
            for _ in 0..2 {
                s.spawn_reclaimed::<D, _>(|| drop(atomic.update(|i| Arc::new(**i + 1))));
            }
        });
        assert_eq!(**atomic.load(), 2);
    });
}

// TODO
/// Consecutive loads must be monotonic without serialized writes.
///
/// See `non_monotonic_loads` for the interleaving making these loads non-monotonic with
/// serialized writes.
#[rstest]
fn monotonic_loads<D: ModelDomain>(
    #[values(d!(1), dm!(1), di!(1), dim!(1))] _domain: D,
    #[values(false, true)] retire_static: bool,
    #[values(false, true)] reclaim_between_store: bool,
) where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    skip_unsupported_immediate!(D, retire_static, reclaim_between_store);
    model::<D>(move || {
        let atomic = StdArc::new(Atomic::<Arc<usize>, D>::new(Arc::new(0)));
        thread::scope(|s| {
            s.spawn_reclaimed::<D, _>(|| {
                atomic.store2(Arc::new(1), retire_static);
            });
            s.spawn_reclaimed::<D, _>(|| {
                atomic.store2(Arc::new(2), retire_static);
                if reclaim_between_store {
                    D::reclaim();
                }
                atomic.store2(Arc::new(3), retire_static);
            });
            s.spawn(|| {
                let a1 = **atomic.load();
                let a2 = atomic.load();
                let a3 = **atomic.load();
                assert!(a1 == **a2 || a3 != a1, "non-monotonic loads");
            });
        });
    });
}

// TODO
/// Consecutive loads may be non-monotonic with serialized writes, if they are concurrent.
///
/// Interleaving of `monotonic_loads` making the loads non-monotonic:
/// 1. the first load writes its slot, then writer A swaps;
/// 2. the first load goes through the slow path, writes `LOADING` in its slot, then A helps it,
///    materializing its helper value `1`, and is delayed before scanning the next slot;
/// 3. writer B stores `2`, which the second load protects; it is kept alive, so the third load
///    uses the next slot;
/// 4. the third load writes its slot, then B stores `3`;
/// 5. the third load goes through the slow path, writes `LOADING` in its slot, then the delayed
///    A helps it with its outdated helper value `1`.
///
/// Ignored, as this interleaving requires about 6 preemptions, which is out of reach for loom.
#[cfg(loom)]
#[rstest]
#[ignore]
#[should_panic(expected = "non-monotonic loads")]
fn non_monotonic_loads<D: ModelDomain>(#[values(dim!(1, serialized))] domain: D)
where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    monotonic_loads(domain, false, false);
}

/// An `Arc<usize>` whose value must always be `TAG`, emulating a distinct pointer type per tag.
///
/// Panics in drop if the value doesn't match (because of unsafe manipulation).
#[derive(Clone)]
struct Tagged<const TAG: usize>(Arc<usize>);
impl<const TAG: usize> Tagged<TAG> {
    fn new() -> Self {
        Self(Arc::new(TAG))
    }
    fn try_retag<const NEW_TAG: usize>(self) -> Result<Tagged<NEW_TAG>, Self> {
        let mut arc = unsafe { ptr::read(&ManuallyDrop::new(self).0) };
        match Arc::get_mut(&mut arc) {
            Some(value) => {
                *value = NEW_TAG;
                Ok(Tagged(arc))
            }
            None => Err(Self(arc)),
        }
    }
}
impl<const TAG: usize> Drop for Tagged<TAG> {
    fn drop(&mut self) {
        assert_eq!(*self.0, TAG, "dropped with the wrong tag");
    }
}
unsafe impl<const TAG: usize> ArcPtr for Tagged<TAG> {
    unsafe fn from_ptr(ptr: *mut ()) -> Self {
        Self(unsafe { ArcPtr::from_ptr(ptr) })
    }
    fn into_ptr(arc: Self) -> *mut () {
        let arc = unsafe { ptr::read(&ManuallyDrop::new(arc).0) };
        ArcPtr::into_ptr(arc)
    }
    fn as_ptr(arc: &Self) -> *mut () {
        ArcPtr::as_ptr(&arc.0)
    }
}

/// An unvalidated protection (the pointer has changed after slot write) can be upgraded by another
/// `Atomic` reusing the same Arc (same address, not necessarily the same type). In that case,
/// this protection should not be used, and the upgrade should be dropped with the appropriate
/// destructor.
///
/// This is obvious as written, but a previous version didn't consider such interleaving, and
/// assumed the protection was upgraded by the same `Atomic` and was thus valid.
#[rstest]
fn unvalidated_upgraded_protection<D: ModelDomain<Reclamation = Immediate>>(
    #[values(
        // Immediate only: deferred reclamation never upgrades a protection.
        di!(1), dim!(1),
    )]
    _domain: D,
) where
    Tagged<0>: Reclaimable<D::Reclamation>,
    Tagged<1>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let a = Atomic::<Tagged<0>, D>::new(Tagged::new());
        let b = Atomic::<Tagged<1>, D>::new(Tagged::new());
        thread::scope(|s| {
            s.spawn(|| {
                if let Ok(arc) = a.swap(Tagged::new()).try_retag() {
                    b.store(arc);
                    b.store(Tagged::new());
                }
            });
            s.spawn(|| drop(a.load()));
        });
    });
}

// TODO
/// If a swap panics during the scan, the old Arc must not be dropped, as protections may not have
/// been upgraded yet.
#[cfg(not(loom))]
#[test]
fn panic_during_write_scan() {
    use std::{
        panic,
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
    };

    // TODO
    /// Isolated domain with one slot, whose `state` panics on its second call, i.e.
    /// at the beginning of the first swap scan following the first load.
    struct PanickingDomain;
    impl Domain for PanickingDomain {
        const PROTECTIONS_PER_NODE: usize = 1;
        type Synchronization = hazarc::domain::Sequential;
        type Reclamation = hazarc::domain::Immediate;
        fn state() -> &'static DomainState<Self> {
            static CALLS: AtomicUsize = AtomicUsize::new(0);
            static LIST: DomainState<PanickingDomain> = DomainState::new();
            if CALLS.fetch_add(1, Relaxed) == 1 {
                panic!("domain state access");
            }
            &LIST
        }
        type NodeStorage =
            &'static std::thread::LocalKey<ManuallyDrop<StdCell<Option<DomainNode<Self>>>>>;
        fn thread_node_storage() -> Self::NodeStorage {
            thread_local! {
                static NODE: ManuallyDrop<StdCell<Option<DomainNode<PanickingDomain>>>> =
                    const { ManuallyDrop::new(StdCell::new(None)) };
            }
            &NODE
        }
        fn on_thread_node_acquired() {
            thread_local! {
                static GUARD: std::mem::DropGuard<(), fn(())> =
                    std::mem::DropGuard::new((), |_| PanickingDomain::release_thread_node());
            }
            GUARD.try_with(|_| ()).ok();
        }
    }

    let atomic = Atomic::<Arc<usize>, PanickingDomain>::new(Arc::new(0));
    let guard = atomic.load();
    let store = || atomic.store(Arc::new(1));
    assert!(panic::catch_unwind(panic::AssertUnwindSafe(store)).is_err());
    assert_eq!(**guard, 0);
    // The old Arc is leaked by the panicking store
    let old_ptr = <Arc<usize> as ArcPtr>::as_ptr(&guard);
    drop(guard);
    drop(unsafe { <Arc<usize> as ArcPtr>::from_ptr(old_ptr) });
}

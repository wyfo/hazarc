use std::{any::TypeId, borrow::Borrow, mem::ManuallyDrop, ptr, sync::Arc as StdArc};

#[cfg(all(feature = "membarrier", not(miri), not(loom)))]
use hazarc::domain::Membarrier as TestBarriers;
use hazarc::{
    arc::ArcPtr,
    atomic::{ArcPtrBorrow, AtomicArcPtr},
    domain::{Domain, DomainExt, Immediate, Reclaimable},
};
use rstest::rstest;

use crate::loom::{model, thread, Arc, Cell, ModelDomain};

mod loom;

type AtomicArc<T, D> = AtomicArcPtr<Arc<T>, D>;
type AtomicOptionArc<T, D> = AtomicArcPtr<Option<Arc<T>>, D>;

// TODO
/// Implements [`ModelDomain`] with immediate reclamation.
macro_rules! immediate_model_domain {
    ($domain:ident) => {
        impl crate::loom::ModelDomain for $domain {
            fn store<A: ArcPtr>(atomic_arc: &AtomicArcPtr<A, Self>, arc: A) {
                atomic_arc.store(arc);
            }

            fn store_and_retire<A: ArcPtr + Send + Sync + 'static>(
                _atomic_arc: StdArc<AtomicArcPtr<A, Self>>,
                _arc: A,
            ) {
                unreachable!("`StoreMode::Retire` is skipped with immediate reclamation")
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
            fn store<A: ArcPtr>(atomic_arc: &AtomicArcPtr<A, Self>, arc: A) {
                atomic_arc.store(arc);
                <Self as DomainExt>::reclaim();
            }

            fn store_and_retire<A: ArcPtr + Send + Sync + 'static>(
                atomic_arc: StdArc<AtomicArcPtr<A, Self>>,
                arc: A,
            ) {
                drop(AtomicArcPtr::swap_static(atomic_arc, arc));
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
        hazarc::domain!(TestDomain(
            slots = $slots,
            reclamation = crate::TestReclamation
        ));
        deferred_model_domain!(TestDomain);
        TestDomain
    }};
}

// TODO
/// Deferred reclamation without automatic reclamation: the tests reclaim explicitly.
// TODO: test `DeferredReclamation::MONOTONIC_STATIC_WRITES = false` (the `AtomicArc` address as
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
        hazarc::domain!(TestDomain(
            slots = $slots,
            synchronization = crate::TestBarriers,
            reclamation = crate::TestReclamation
        ));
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
        hazarc::domain!(TestDomain(
            slots = $slots,
            reclamation = hazarc::domain::Immediate<$serialized>
        ));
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
        hazarc::domain!(TestDomain(
            slots = $slots,
            synchronization = crate::TestBarriers,
            reclamation = hazarc::domain::Immediate<$serialized>
        ));
        immediate_model_domain!(TestDomain);
        TestDomain
    }};
}

// TODO
/// How an Arc is stored in an `AtomicArc`, and its previous Arc reclaimed.
#[derive(Clone, Copy)]
enum StoreMode {
    // TODO
    /// [`ModelDomain::store`], i.e. `AtomicArc::store` followed by a reclamation with deferred
    /// reclamation (a detached retire).
    Store,
    // TODO
    /// `AtomicArcPtr::swap_static`, only with deferred reclamation: otherwise, it would only
    /// store, so the test is skipped, see [`skip_unsupported_mode!`].
    Retire,
}

// TODO
/// Returns from the test if the store mode is not supported by the domain.
macro_rules! skip_unsupported_mode {
    ($mode:expr, $domain:ty) => {
        let reclamation = TypeId::of::<<$domain as Domain>::Reclamation>();
        if matches!($mode, StoreMode::Retire)
            && [TypeId::of::<Immediate>(), TypeId::of::<Immediate<true>>()].contains(&reclamation)
        {
            return;
        }
    };
}

// TODO
/// A writer of an `AtomicArc`.
///
/// On a `std::sync::Arc`, not modeled by loom, as `AtomicArcPtr::swap_static` requires a
/// `'static` `StableAtomicArcRef`: the reference count of a modeled Arc would only add interleavings.
struct Reclaimed<'a, A: ArcPtr, D: Domain> {
    atomic_arc: &'a StdArc<AtomicArcPtr<A, D>>,
    mode: StoreMode,
}

impl<'a, A: ArcPtr + Send + Sync + 'static, D: ModelDomain> Reclaimed<'a, A, D> {
    fn new(atomic_arc: &'a StdArc<AtomicArcPtr<A, D>>, mode: StoreMode) -> Self {
        Self { atomic_arc, mode }
    }

    // TODO
    /// Stores the Arc; with [`StoreMode::Retire`], the previous one must be reclaimed by
    /// [`Self::reclaim`].
    fn store(&mut self, arc: A) {
        let atomic_arc = self.atomic_arc.clone();
        match self.mode {
            StoreMode::Store => D::store(&atomic_arc, arc),
            StoreMode::Retire => D::store_and_retire(atomic_arc, arc),
        }
    }

    fn reclaim(&mut self) {
        D::reclaim();
    }
}

#[rstest]
fn is_outdated<D: ModelDomain<Reclamation = Immediate>>(#[values(di!(0))] _domain: D)
where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let atomic_arc = AtomicArc::<usize, D>::new(Arc::new(0));
        let borrow = atomic_arc.load();
        assert!(!borrow.is_outdated(&atomic_arc));
        let old = atomic_arc.swap(Arc::new(1));
        assert!(borrow.is_outdated(&atomic_arc));
        atomic_arc.store(old);
        assert!(!borrow.is_outdated(&atomic_arc));
        drop(borrow);
    });
}

#[rstest]
fn concurrent_loads<D: ModelDomain>(
    #[values(
        d!(1), dm!(1), di!(1), dim!(1), di!(1, serialized), dim!(1, serialized),
    )]
    _domain: D,
    #[values(StoreMode::Store, StoreMode::Retire)] mode: StoreMode,
) where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    skip_unsupported_mode!(mode, D);
    model::<D>(move || {
        let check_borrow = |b: &usize| assert!([0, 1, 2].contains(b));
        let atomic_arc = StdArc::new(AtomicArc::<usize, D>::new(Arc::new(0)));
        thread::scope(|s| {
            s.spawn(|| check_borrow(&atomic_arc.load()));
            s.spawn(|| check_borrow(&atomic_arc.load()));
            s.spawn(|| {
                let mut reclaimed = Reclaimed::new(&atomic_arc, mode);
                reclaimed.store(Arc::new(1));
                reclaimed.store(Arc::new(2));
                reclaimed.reclaim();
            });
        });
        D::reclaim();
    });
}

#[rstest]
fn concurrent_loads_other_atomic_arc<D: ModelDomain>(
    #[values(
        d!(0), d!(1), d!(8), dm!(0), dm!(1), dm!(8), di!(0), di!(1), di!(8), dim!(0), dim!(1),
        dim!(8),
    )]
    _domain: D,
) where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let check_borrow = |b: &_| assert!([0, 1].contains(b));
        let atomic_arc = AtomicArc::<usize, D>::new(Arc::new(0));
        let other = AtomicArc::<usize, D>::new(Arc::new(42));
        thread::scope(|s| {
            s.spawn(|| {
                let borrow1 = atomic_arc.load();
                let other_borrow = other.load();
                let borrow2 = atomic_arc.load();
                check_borrow(&borrow1);
                assert_eq!(**other_borrow, 42);
                check_borrow(&borrow2);
            });
            s.spawn(|| D::store(&atomic_arc, Arc::new(1)));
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
        let check_borrow = |b: &_| assert!([0, 1].contains(b));
        let arc = Arc::new(0);
        let atomic_arc = AtomicArc::<usize, D>::new(arc.clone());
        thread::scope(|s| {
            s.spawn(|| {
                let borrow = atomic_arc.load();
                check_borrow(&borrow);
                check_borrow(&atomic_arc.load());
            });
            s.spawn(|| D::store(&atomic_arc, arc.clone()));
            s.spawn(|| D::store(&atomic_arc, Arc::new(1)));
        });
        drop(atomic_arc);
        // TODO
        // The Arc may have been retired with deferred reclamation
        D::reclaim();
        assert!(!D::has_retired(), "retired Arcs still borrowed");
        assert_eq!(Arc::strong_count(&arc), 1);
    });
}

// TODO
/// With deferred reclamation, `AtomicArc::store` retires the previous Arc, which is reclaimed once
/// no longer borrowed.
#[rstest]
fn retire_deferred_arc_clones<D: ModelDomain>(#[values(d!(1), dm!(1))] _domain: D)
where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    model::<D>(move || {
        let arc = Arc::new(0usize);
        let atomic_arc1 = AtomicArcPtr::<_, D>::new(arc.clone());
        let atomic_arc2 = AtomicArcPtr::<_, D>::new(arc.clone());
        let borrow = atomic_arc1.load();
        // TODO
        // The same Arc retired twice, in two batches
        atomic_arc1.store(Arc::new(1));
        atomic_arc2.store(Arc::new(2));
        assert_eq!(Arc::strong_count(&arc), 3);
        assert_eq!(D::reclaim(), 0);
        drop(borrow);
        assert_eq!(D::reclaim(), 2);
        assert_eq!(Arc::strong_count(&arc), 1);
        // TODO
        // The previous Arc of the first store is not borrowed, unlike the second one
        atomic_arc1.store(arc.clone());
        let borrow = atomic_arc1.load();
        atomic_arc1.store(Arc::new(3));
        assert_eq!(D::reclaim(), 1);
        drop(borrow);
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
        let check_borrow = |b: &_| assert!([0, 1, 2].contains(b));
        let atomic_arc = AtomicArc::<usize, D>::new(Arc::new(0));
        thread::scope(|s| {
            s.spawn(|| {
                let swapped = atomic_arc.swap(Arc::new(1));
                let swapped = swapped.borrow();
                assert!(**swapped == 0 || **swapped == 2);
                D::reclaim();
            });
            s.spawn(|| {
                let swapped = atomic_arc.swap(Arc::new(2));
                let swapped = swapped.borrow();
                assert!(**swapped == 0 || **swapped == 1);
                D::reclaim();
            });
            s.spawn(|| {
                let guard = atomic_arc.load();
                check_borrow(&guard);
                check_borrow(&atomic_arc.load());
                check_borrow(&atomic_arc.load());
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
        let check_borrow = |b: &Option<ArcPtrBorrow<Arc<_>, _>>| {
            assert!([Some(0), Some(1), None].contains(&b.as_ref().map(|b| ***b)));
        };
        let atomic_arc = AtomicOptionArc::<usize, D>::new(Some(Arc::new(0)));
        thread::scope(|s| {
            s.spawn(|| {
                let swapped = atomic_arc.swap(Some(Arc::new(1)));
                let swapped = swapped.borrow();
                assert!(swapped.as_deref() == Some(&0) || swapped.is_none());
                D::reclaim();
            });
            s.spawn(|| {
                let swapped = atomic_arc.swap(None);
                let swapped = swapped.borrow();
                assert!(swapped.as_deref() == Some(&1) || swapped.as_deref() == Some(&0));
                D::reclaim();
            });
            s.spawn(|| {
                let guard = atomic_arc.load_opt();
                check_borrow(&guard);
                check_borrow(&atomic_arc.load_opt());
                check_borrow(&atomic_arc.load_opt());
            });
        });
    });
}

#[rstest]
fn drop_atomic_arc_with_active_borrow<D: ModelDomain>(
    #[values(d!(1), dm!(1), di!(1), dim!(1))] _domain: D,
) where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let atomic_arc = AtomicArc::<usize, D>::new(Arc::new(0));
        let borrow = atomic_arc.load();
        drop(atomic_arc);
        drop(borrow);
    });
}

#[rstest]
fn drop_borrow_in_another_thread<D: ModelDomain>(
    #[values(d!(1), dm!(1), di!(1), dim!(1))] _domain: D,
) where
    Option<Arc<usize>>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let atomic_arc = AtomicOptionArc::<usize, D>::new(Some(Arc::new(0)));
        thread::scope(|s| {
            let borrow = s.spawn(|| atomic_arc.load());
            s.spawn(|| D::store(&atomic_arc, None));
            drop(borrow.join().unwrap());
        });
    });
}

/// A read-only cell written on drop, to check that borrow happens before drop.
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

/// The use of a borrow must happen before the drop of the swapped Arc by the writer.
#[rstest]
fn borrow_happens_before_drop<D: ModelDomain>(
    #[values(
        d!(1), dm!(1), di!(1), dim!(1),
    )]
    _domain: D,
    #[values(StoreMode::Store, StoreMode::Retire)] mode: StoreMode,
) where
    Arc<WriteOnDrop>: Reclaimable<D::Reclamation>,
{
    skip_unsupported_mode!(mode, D);
    model::<D>(move || {
        let atomic_arc = StdArc::new(AtomicArc::<WriteOnDrop, D>::new(Arc::new(
            WriteOnDrop::new(),
        )));
        thread::scope(|s| {
            s.spawn(|| assert_eq!(atomic_arc.load().read(), 0));
            s.spawn(|| {
                let mut reclaimed = Reclaimed::new(&atomic_arc, mode);
                reclaimed.store(Arc::new(WriteOnDrop::new()));
                reclaimed.reclaim();
            });
        });
        D::reclaim();
    });
}

// TODO
/// A reclamation of Arcs retired by another thread must happen after the uses of their borrows,
/// including the ones released after its scan.
///
/// The scan may read a stale `LOADING` value in the slot of a slow-path load which has since
/// completed, used its borrow and released it; the invalidation of the pending load (the Arcs
/// being retired detached) then fails its compare-exchange on the released slot, after the final
/// fence of the scan, so it must synchronize with that release before the retired Arcs are dropped
/// (the drop writes the cell read through the borrow).
///
/// The first store allocates the ring, flagged, so the second one takes the path storing `tail`.
#[rstest]
fn borrow_released_after_scan_happens_before_drop<D: ModelDomain>(
    #[values(d!(1), dm!(1))] _domain: D,
) where
    Arc<WriteOnDrop>: Reclaimable<D::Reclamation>,
{
    model::<D>(move || {
        let atomic_arc = AtomicArc::<WriteOnDrop, D>::new(Arc::new(WriteOnDrop::new()));
        thread::scope(|s| {
            s.spawn(|| {
                atomic_arc.store(Arc::new(WriteOnDrop::new()));
                atomic_arc.store(Arc::new(WriteOnDrop::new()));
            });
            s.spawn(|| {
                D::reclaim();
            });
            s.spawn(|| assert_eq!(atomic_arc.load().read(), 0));
        });
        D::reclaim();
    });
}

#[rstest]
fn reuse_slot_dropped_in_another_thread<D: ModelDomain>(
    #[values(d!(1), d!(8), dm!(1), dm!(8), di!(1), di!(8), dim!(1), dim!(8))] _domain: D,
) where
    Arc<WriteOnDrop>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let atomic_arc = AtomicArc::<WriteOnDrop, D>::new(Arc::new(WriteOnDrop::new()));
        let borrow = atomic_arc.load();
        // Wrap the round-robin around, so the next load reuses the slot of `borrow`
        for _ in 1..D::BORROW_SLOT_COUNT {
            drop(atomic_arc.load());
        }
        // The node is reused by the next loading thread
        D::release_thread_local_node();
        thread::scope(|s| {
            s.spawn(move || drop(borrow));
            s.spawn(|| {
                let borrow = atomic_arc.load();
                D::store(&atomic_arc, Arc::new(WriteOnDrop::new()));
                assert_eq!(borrow.read(), 0);
            });
        });
    });
}

#[cfg(not(loom))] // loom doesn't support the spin loops used to force the interleaving
#[rstest]
fn reused_slot_borrow_happens_before_drop<D: ModelDomain>(
    #[values(d!(1), dm!(1), di!(1), dim!(1))] _domain: D,
) where
    Arc<WriteOnDrop>: Reclaimable<D::Reclamation>,
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    let atomic_arc = AtomicArc::<WriteOnDrop, D>::new(Arc::new(WriteOnDrop::new()));
    let other = AtomicArc::<usize, D>::new(Arc::new(0));
    let borrow = atomic_arc.load();
    // The node is reused by the next loading thread
    D::release_thread_local_node();
    // Relaxed flags, so the threads are ordered without being synchronized
    let wait = |flag: &AtomicBool| {
        while !flag.load(Relaxed) {
            thread::yield_now();
        }
    };
    let (dropped, reused) = (AtomicBool::new(false), AtomicBool::new(false));
    thread::scope(|s| {
        s.spawn(|| {
            assert_eq!(borrow.read(), 0);
            drop(borrow);
            dropped.store(true, Relaxed);
        });
        s.spawn(|| {
            wait(&dropped);
            // Reuses the slot of the dropped borrow
            drop(other.load());
            reused.store(true, Relaxed);
        });
        s.spawn(|| {
            wait(&reused);
            // TODO
            // store must be done in a separate thread, otherwise its fence(Acquire) would
            // synchronize with the borrow release loaded with Relaxed. With deferred reclamation,
            // the reclamation must happen in this thread too, otherwise the drop only happens at
            // the end of the scope, obviously after the borrow.
            D::store(&atomic_arc, Arc::new(WriteOnDrop::new()));
        });
    });
}

/// With `domain-gc`, the borrow's node may be deallocated right after its slot is reset, while the
/// guard drop still holds a reference to the slot.
#[rstest]
fn drop_atomic_arc_concurrent_borrow_drop<D: ModelDomain>(
    #[values(d!(1), dm!(1), di!(1), dim!(1))] _domain: D,
) where
    Arc<WriteOnDrop>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let atomic_arc = AtomicArc::<WriteOnDrop, D>::new(Arc::new(WriteOnDrop::new()));
        let borrow = atomic_arc.load();
        D::release_thread_local_node();
        thread::scope(|s| {
            s.spawn(move || drop(atomic_arc));
            s.spawn(move || {
                assert_eq!(borrow.read(), 0);
                drop(borrow);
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
        let x = AtomicOptionArc::<(), D>::new(None);
        let y = AtomicOptionArc::<(), D>::new(None);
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
        let atomic_arc = AtomicArc::<usize, D>::new(Arc::new(0));
        thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    drop(atomic_arc.update(|i| Arc::new(**i + 1)));
                    D::reclaim();
                });
            }
        });
        assert_eq!(**atomic_arc.load(), 2);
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
    #[values(StoreMode::Store, StoreMode::Retire)] mode: StoreMode,
) where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    skip_unsupported_mode!(mode, D);
    model::<D>(move || {
        let atomic_arc = StdArc::new(AtomicArc::<usize, D>::new(Arc::new(0)));
        thread::scope(|s| {
            s.spawn(|| {
                let mut reclaimed = Reclaimed::new(&atomic_arc, mode);
                reclaimed.store(Arc::new(1));
                reclaimed.reclaim();
            });
            s.spawn(|| {
                let mut reclaimed = Reclaimed::new(&atomic_arc, mode);
                reclaimed.store(Arc::new(2));
                reclaimed.store(Arc::new(3));
                reclaimed.reclaim();
            });
            s.spawn(|| {
                let a1 = **atomic_arc.load();
                let a2 = atomic_arc.load();
                let a3 = **atomic_arc.load();
                assert!(a1 == **a2 || a3 != a1, "non-monotonic loads");
            });
        });
        D::reclaim();
    });
}

// TODO
/// Consecutive loads may be non-monotonic with serialized writes, if they are concurrent.
///
/// Interleaving of `monotonic_loads` making the loads non-monotonic:
/// 1. the first load writes its slot, then writer A swaps;
/// 2. the first load goes through the slow path, writes `LOADING` in its slot, then A helps it,
///    materializing its helper value `1`, and is delayed before scanning the next slot;
/// 3. writer B stores `2`, which the second load borrows; it is kept alive, so the third load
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
    monotonic_loads(domain, StoreMode::Store);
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

/// An unvalidated borrow (the pointer has changed after slot write) can be upgraded by another
/// `AtomicArc` reusing the same Arc (same address, not necessarily the same type). In that case,
/// this borrow should not be used, and the upgrade should be dropped with the appropriate
/// destructor.
///
/// This is obvious as written, but a previous version didn't consider such interleaving, and
/// assumed the borrow was upgraded by the same `AtomicArc` and was thus valid.
#[rstest]
fn unvalidated_transferred_borrow<D: ModelDomain<Reclamation = Immediate>>(
    #[values(
        // Immediate only: deferred reclamation never upgrades a borrow.
        di!(1), dim!(1),
    )]
    _domain: D,
) where
    Tagged<0>: Reclaimable<D::Reclamation>,
    Tagged<1>: Reclaimable<D::Reclamation>,
{
    model::<D>(|| {
        let a = AtomicArcPtr::<Tagged<0>, D>::new(Tagged::new());
        let b = AtomicArcPtr::<Tagged<1>, D>::new(Tagged::new());
        thread::scope(|s| {
            s.spawn(|| {
                if let Ok(arc) = a.swap(Tagged::new()).try_retag() {
                    D::store(&b, arc);
                    D::store(&b, Tagged::new());
                }
            });
            s.spawn(|| drop(a.load()));
        });
    });
}

/// The domain GC, triggered by the release of the reader's node at the end of its thread, must
/// not deallocate the nodes while the writer traverses them.
#[cfg(feature = "domain-gc")]
#[rstest]
fn gc_concurrent_write<D: ModelDomain>(
    #[values(d!(1), dm!(1), di!(1), dim!(1))] _domain: D,
    #[values(StoreMode::Store, StoreMode::Retire)] mode: StoreMode,
) where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    skip_unsupported_mode!(mode, D);
    model::<D>(move || {
        let atomic_arc = StdArc::new(AtomicArc::<usize, D>::new(Arc::new(0)));
        thread::scope(|s| {
            s.spawn(|| drop(atomic_arc.load()));
            s.spawn(|| {
                let mut reclaimed = Reclaimed::new(&atomic_arc, mode);
                reclaimed.store(Arc::new(1));
                reclaimed.reclaim();
            });
        });
        D::reclaim();
    });
}

// TODO
/// If a swap panics during the scan, the old Arc must not be dropped, as borrows may not have
/// been upgraded yet.
#[cfg(not(loom))]
#[test]
fn panic_during_write_scan() {
    use std::{
        cell::Cell,
        panic,
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
    };

    use hazarc::domain::{Domain, DomainList, DomainNodeRef};

    // TODO
    /// Isolated domain with one borrow slot, whose `static_list` panics on its second call, i.e.
    /// at the beginning of the first swap scan following the first load.
    struct PanickingDomain;
    thread_local! {
        static LOCAL: Cell<Option<DomainNodeRef<PanickingDomain>>> = const { Cell::new(None) };
    }
    unsafe impl Domain for PanickingDomain {
        const BORROW_SLOT_COUNT: usize = 1;
        type Synchronization = hazarc::domain::Sequential;
        type Reclamation = hazarc::domain::Immediate;
        fn static_list() -> &'static DomainList<Self> {
            static CALLS: AtomicUsize = AtomicUsize::new(0);
            static LIST: DomainList<PanickingDomain> = DomainList::new();
            if CALLS.fetch_add(1, Relaxed) == 1 {
                panic!("static list access");
            }
            &LIST
        }
        fn get_thread_local_node() -> Option<DomainNodeRef<Self>> {
            LOCAL.with(Cell::get)
        }
        unsafe fn set_thread_local_node(node: Option<DomainNodeRef<Self>>) {
            LOCAL.with(|local| local.set(node));
        }
    }

    let atomic_arc = AtomicArc::<usize, PanickingDomain>::new(Arc::new(0));
    let borrow = atomic_arc.load();
    let store = || atomic_arc.store(Arc::new(1));
    assert!(panic::catch_unwind(panic::AssertUnwindSafe(store)).is_err());
    assert_eq!(**borrow, 0);
    // The old Arc is leaked by the panicking store
    let old_ptr = <Arc<usize> as ArcPtr>::as_ptr(&borrow);
    drop(borrow);
    drop(unsafe { <Arc<usize> as ArcPtr>::from_ptr(old_ptr) });
}

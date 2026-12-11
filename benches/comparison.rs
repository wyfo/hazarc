use std::{
    cell::Cell,
    hint,
    hint::black_box,
    mem::{DropGuard, ManuallyDrop},
    sync::{
        atomic::{
            AtomicBool, AtomicUsize,
            Ordering::{AcqRel, Acquire, Relaxed},
        },
        Arc, Barrier, RwLock, RwLockReadGuard,
    },
    thread::{self, LocalKey},
};

use arc_swap::{ArcSwap, ArcSwapOption, Guard};
use crossbeam_epoch as epoch;
use divan::Bencher;
#[cfg(all(feature = "pthread-domain", unix))]
use hazarc::pthread::{PthreadKey, PthreadKeyCreated};
use hazarc::{
    domain::{
        Domain, DomainExt, DomainNode, DomainState, Immediate, Membarrier, Reclaimable, Sequential,
        ThresholdReclamation,
    },
    DefaultDomain,
};

// TODO
// Declares a domain with a std thread-local node: a const thread-local without destructor (no
// lazy initialization check on access), released at the thread's exit by the destructor of a
// second thread-local, registered when the node is acquired.
macro_rules! domain {
    ($name:ident, $synchronization:ty, $reclamation:ty $(, $slots:expr)?) => {
        struct $name;
        impl Domain for $name {
            const PROTECTIONS_PER_NODE: usize = domain!(@slots $($slots)?);
            type Synchronization = $synchronization;
            type Reclamation = $reclamation;
            type NodeStorage = &'static LocalKey<ManuallyDrop<Cell<Option<DomainNode<Self>>>>>;
            fn state() -> &'static DomainState<Self> {
                static STATE: DomainState<$name> = DomainState::new();
                &STATE
            }
            #[inline(always)]
            fn thread_node_storage() -> Self::NodeStorage {
                thread_local! {
                    static NODE: ManuallyDrop<Cell<Option<DomainNode<$name>>>> =
                        const { ManuallyDrop::new(Cell::new(None)) };
                }
                &NODE
            }
            fn on_thread_node_acquired() {
                thread_local! {
                    static GUARD: DropGuard<(), fn(())> =
                        DropGuard::new((), |_| $name::release_thread_node());
                }
                GUARD.try_with(|_| ()).ok();
            }
        }
    };
    (@slots) => { DefaultDomain::PROTECTIONS_PER_NODE };
    (@slots $slots:expr) => { $slots };
}

// TODO
// Declares a domain with a pthread thread-local node, given by `$init`, e.g.
// `Self::key().create()`.
#[cfg(all(feature = "pthread-domain", unix))]
macro_rules! pthread_domain {
    ($name:ident, $synchronization:ty, $reclamation:ty; $init:expr) => {
        struct $name;
        impl $name {
            fn key() -> &'static PthreadKey<Self> {
                static KEY: PthreadKey<$name> = PthreadKey::new();
                &KEY
            }
        }
        impl Domain for $name {
            const PROTECTIONS_PER_NODE: usize = DefaultDomain::PROTECTIONS_PER_NODE;
            type Synchronization = $synchronization;
            type Reclamation = $reclamation;
            type NodeStorage = PthreadKeyCreated<Self>;
            fn state() -> &'static DomainState<Self> {
                static STATE: DomainState<$name> = DomainState::new();
                &STATE
            }
            #[inline(always)]
            fn thread_node_storage() -> Self::NodeStorage {
                $init
            }
        }
    };
}

trait LoadBench: Default + Send + Sync {
    const SLOT_COUNT: usize = 0;
    type Guard<'a>
    where
        Self: 'a;
    fn load(&self) -> Self::Guard<'_>;
    fn bench_load(b: Bencher, threads: bool) {
        let x = black_box(Self::default());
        drop(x.load());
        if threads {
            b.bench(|| drop(x.load()));
        } else {
            b.bench_local(|| drop(x.load()));
        }
    }
    fn bench_load_no_slot(b: Bencher) {
        let x = black_box(Self::default());
        let _guards = (0..Self::SLOT_COUNT).map(|_| x.load()).collect::<Vec<_>>();
        b.bench_local(|| drop(x.load()));
    }
}
// TODO
/// Distinct Arcs stored in turn, so that stores actually replace the stored pointer, and so that
/// a retired pointer is no longer protected once the readers have moved on.
struct ArcPool {
    arcs: Vec<Arc<usize>>,
    next: usize,
}
impl ArcPool {
    fn new() -> Self {
        Self {
            arcs: (0..64).map(Arc::new).collect(),
            next: 0,
        }
    }
    fn next(&mut self) -> Arc<usize> {
        self.next = (self.next + 1) % self.arcs.len();
        self.arcs[self.next].clone()
    }
}

trait StoreBench: LoadBench + From<Arc<usize>> {
    fn store(&self, arc: Arc<usize>);
    fn bench_load_contended(b: Bencher, threads: bool) {
        let mut arcs = ArcPool::new();
        let x = black_box(Self::from(arcs.next()));
        drop(x.load());
        let started = AtomicBool::new(false);
        let stop = AtomicBool::new(false);
        thread::scope(|s| {
            s.spawn(|| {
                started.store(true, Relaxed);
                while !stop.load(Relaxed) {
                    x.store(arcs.next());
                    for _ in 0..8 {
                        hint::spin_loop();
                    }
                }
            });
            while !started.load(Relaxed) {
                hint::spin_loop();
            }
            let load = || drop(x.load());
            if threads {
                b.bench(load);
            } else {
                b.bench_local(load);
            }
            stop.store(true, Relaxed);
        });
    }

    fn bench_store(b: Bencher, threads: usize) {
        let mut arcs = ArcPool::new();
        let x = black_box(Self::from(arcs.next()));
        let barrier = Barrier::new(threads);
        thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    drop(x.load());
                    barrier.wait();
                });
            }
        });
        b.bench_local(|| x.store(arcs.next()));
    }

    fn bench_store_contended(b: Bencher, threads: usize) {
        let mut arcs = ArcPool::new();
        let atomic = black_box(Self::from(arcs.next()));
        let started = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    started.fetch_add(1, Relaxed);
                    while !stop.load(Relaxed) {
                        let _guard = atomic.load();
                        for _ in 0..8 {
                            hint::spin_loop();
                        }
                    }
                });
            }
            while started.load(Relaxed) != threads {
                hint::spin_loop();
            }
            b.bench_local(|| atomic.store(arcs.next()));
            stop.store(true, Relaxed);
        });
    }
}

impl LoadBench for ArcSwap<usize> {
    const SLOT_COUNT: usize = 8;
    type Guard<'a> = Guard<Arc<usize>>;
    fn load(&self) -> Self::Guard<'_> {
        self.load()
    }
}
impl StoreBench for ArcSwap<usize> {
    fn store(&self, arc: Arc<usize>) {
        self.store(arc);
    }
}
impl LoadBench for ArcSwapOption<usize> {
    const SLOT_COUNT: usize = 8;
    type Guard<'a> = Guard<Option<Arc<usize>>>;
    fn load(&self) -> Self::Guard<'_> {
        self.load()
    }
}

// TODO
/// A crossbeam-epoch `Atomic`, holding an Arc to be compared on the same data; a load pins the
/// thread, and the guard keeps it pinned.
struct Epoch(epoch::Atomic<Arc<usize>>);
impl Default for Epoch {
    fn default() -> Self {
        Self::from(Arc::default())
    }
}
impl From<Arc<usize>> for Epoch {
    fn from(arc: Arc<usize>) -> Self {
        Self(epoch::Atomic::new(arc))
    }
}
impl LoadBench for Epoch {
    type Guard<'a> = epoch::Guard;
    fn load(&self) -> Self::Guard<'_> {
        let guard = epoch::pin();
        black_box(self.0.load(Acquire, &guard));
        guard
    }
}
impl StoreBench for Epoch {
    fn store(&self, arc: Arc<usize>) {
        let guard = epoch::pin();
        let prev = self.0.swap(epoch::Owned::new(arc), AcqRel, &guard);
        // SAFETY: swapped out, so no longer reachable by new loads
        unsafe { guard.defer_destroy(prev) };
    }
}
impl Drop for Epoch {
    fn drop(&mut self) {
        // SAFETY: no concurrent access with `&mut self`, and the pointer is never null
        drop(unsafe { self.0.load(Relaxed, epoch::unprotected()).into_owned() });
    }
}

impl<D: Domain> LoadBench for hazarc::Atomic<Arc<usize>, D>
where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    const SLOT_COUNT: usize = D::PROTECTIONS_PER_NODE;
    type Guard<'a> = hazarc::Guard<Arc<usize>, D>;
    fn load(&self) -> Self::Guard<'_> {
        self.load()
    }
}
impl<D: Domain> StoreBench for hazarc::Atomic<Arc<usize>, D>
where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    fn store(&self, arc: Arc<usize>) {
        self.store(arc);
    }
}
impl<D: Domain> LoadBench for hazarc::Atomic<Option<Arc<usize>>, D>
where
    Option<Arc<usize>>: Reclaimable<D::Reclamation>,
{
    const SLOT_COUNT: usize = D::PROTECTIONS_PER_NODE;
    type Guard<'a> = Option<hazarc::Guard<Arc<usize>, D>>;
    fn load(&self) -> Self::Guard<'_> {
        self.load_opt()
    }
}
// TODO
// Loads with `Atomic::load_transient`.
struct LoadTransient<D: Domain>(hazarc::Atomic<Arc<usize>, D>)
where
    Arc<usize>: Reclaimable<D::Reclamation>;
impl<D: Domain> Default for LoadTransient<D>
where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    fn default() -> Self {
        Self(Default::default())
    }
}
impl<D: Domain> LoadBench for LoadTransient<D>
where
    Arc<usize>: Reclaimable<D::Reclamation>,
{
    const SLOT_COUNT: usize = D::PROTECTIONS_PER_NODE;
    type Guard<'a> = hazarc::Guard<Arc<usize>, D>;
    fn load(&self) -> Self::Guard<'_> {
        self.0.load_transient()
    }
}
#[cfg(all(feature = "pthread-domain", unix))]
pthread_domain!(PthreadDomain, Membarrier, ThresholdReclamation; Self::key().create());
#[cfg(all(feature = "pthread-domain", unix))]
pthread_domain! {
    UnsafePthreadDomain, Membarrier, ThresholdReclamation;
    // SAFETY: the key is created before using the domain in `hazarc_load_pthread_unsafe`
    unsafe { Self::key().assume_created() }
}

impl LoadBench for RwLock<Arc<usize>> {
    type Guard<'a> = RwLockReadGuard<'a, Arc<usize>>;
    fn load(&self) -> Self::Guard<'_> {
        self.read().unwrap()
    }
}
impl StoreBench for RwLock<Arc<usize>> {
    fn store(&self, arc: Arc<usize>) {
        *self.write().unwrap() = arc;
    }
}

#[derive(Default)]
struct RwLockClone<T>(RwLock<T>);
impl LoadBench for RwLockClone<Arc<usize>> {
    type Guard<'a> = Arc<usize>;
    fn load(&self) -> Self::Guard<'_> {
        self.0.read().unwrap().clone()
    }
}
impl From<Arc<usize>> for RwLockClone<Arc<usize>> {
    fn from(arc: Arc<usize>) -> Self {
        Self(RwLock::new(arc))
    }
}
impl StoreBench for RwLockClone<Arc<usize>> {
    fn store(&self, arc: Arc<usize>) {
        *self.0.write().unwrap() = arc;
    }
}

struct Aarc(aarc::AtomicArc<usize>);
impl Default for Aarc {
    fn default() -> Self {
        Self(aarc::AtomicArc::new(0))
    }
}
impl LoadBench for Aarc {
    type Guard<'a> = Option<aarc::Guard<'static, usize>>;
    fn load(&self) -> Self::Guard<'_> {
        self.0.load()
    }
}
impl LoadBench for aarc::AtomicArc<usize> {
    type Guard<'a> = Option<aarc::Guard<'static, usize>>;
    fn load(&self) -> Self::Guard<'_> {
        self.load()
    }
}

#[derive(Default)]
struct LoadSpin<T>(T);
impl<T: LoadBench> LoadBench for LoadSpin<T> {
    const SLOT_COUNT: usize = T::SLOT_COUNT;
    type Guard<'a>
        = T::Guard<'a>
    where
        Self: 'a;
    fn load(&self) -> Self::Guard<'_> {
        hint::spin_loop();
        self.0.load()
    }
}

#[divan::bench]
fn arcswap_load(b: Bencher) {
    ArcSwap::bench_load(b, false);
}
#[divan::bench]
fn arcswap_load_spin(b: Bencher) {
    LoadSpin::<ArcSwap<_>>::bench_load(b, false);
}
#[divan::bench]
fn arcswap_load_no_slot(b: Bencher) {
    ArcSwap::bench_load_no_slot(b);
}
#[divan::bench]
fn arcswap_load_no_slot_spin(b: Bencher) {
    LoadSpin::<ArcSwap<_>>::bench_load_no_slot(b);
}
#[divan::bench]
fn arcswap_load_none(b: Bencher) {
    ArcSwapOption::bench_load(b, false);
}
#[divan::bench]
fn arcswap_load_contended(b: Bencher) {
    ArcSwap::bench_load_contended(b, false);
}
#[divan::bench(args = [0, 1, 2, 4, 8, 16])]
fn arcswap_store(b: Bencher, threads: usize) {
    ArcSwap::bench_store(b, threads);
}
#[divan::bench(args = [0, 1, 2, 4, 8, 16])]
fn arcswap_store_contended(b: Bencher, threads: usize) {
    ArcSwap::bench_store_contended(b, threads);
}

#[divan::bench]
fn epoch_load(b: Bencher) {
    Epoch::bench_load(b, false);
}
#[divan::bench]
fn epoch_load_contended(b: Bencher) {
    Epoch::bench_load_contended(b, false);
}

#[divan::bench]
fn aarc_load(b: Bencher) {
    Aarc::bench_load(b, false);
}
#[divan::bench]
fn aarc_load_none(b: Bencher) {
    aarc::AtomicArc::<usize>::bench_load(b, false);
}

#[divan::bench]
fn hazarc_load(b: Bencher) {
    domain!(D, Membarrier, ThresholdReclamation);
    hazarc::Atomic::<Arc<_>, D>::bench_load(b, false);
}
#[divan::bench]
fn hazarc_load_default_domain(b: Bencher) {
    hazarc::Atomic::<Arc<_>, DefaultDomain>::bench_load(b, false);
}
#[cfg(all(feature = "pthread-domain", unix))]
#[divan::bench]
fn hazarc_load_pthread(b: Bencher) {
    hazarc::Atomic::<Arc<_>, PthreadDomain>::bench_load(b, false);
}
#[cfg(all(feature = "pthread-domain", unix))]
#[divan::bench]
fn hazarc_load_pthread_unsafe(b: Bencher) {
    UnsafePthreadDomain::key().create();
    hazarc::Atomic::<Arc<_>, UnsafePthreadDomain>::bench_load(b, false);
}
#[divan::bench]
fn hazarc_load_transient(b: Bencher) {
    domain!(D, Membarrier, ThresholdReclamation);
    LoadTransient::<D>::bench_load(b, false);
}
#[divan::bench]
fn hazarc_load_spin(b: Bencher) {
    domain!(D, Membarrier, ThresholdReclamation);
    LoadSpin::<hazarc::Atomic<Arc<_>, D>>::bench_load(b, false);
}
#[divan::bench]
fn hazarc_load_no_slot(b: Bencher) {
    domain!(D, Membarrier, ThresholdReclamation);
    hazarc::Atomic::<Arc<_>, D>::bench_load_no_slot(b);
}
#[divan::bench]
fn hazarc_load_no_slot_spin(b: Bencher) {
    domain!(D, Membarrier, ThresholdReclamation);
    LoadSpin::<hazarc::Atomic<Arc<_>, D>>::bench_load_no_slot(b);
}
#[divan::bench]
fn hazarc_load_none(b: Bencher) {
    domain!(D, Membarrier, ThresholdReclamation);
    hazarc::Atomic::<Option<Arc<_>>, D>::bench_load(b, false);
}
#[divan::bench]
fn hazarc_load_contended(b: Bencher) {
    domain!(D, Membarrier, ThresholdReclamation);
    hazarc::Atomic::<Arc<_>, D>::bench_load_contended(b, false);
}
#[divan::bench(args = [0, 1, 2, 4, 8, 16])]
fn hazarc_store(b: Bencher, threads: usize) {
    domain!(D, Membarrier, ThresholdReclamation);
    hazarc::Atomic::<Arc<_>, D>::bench_store(b, threads);
}
#[divan::bench(args = [0, 1, 2, 4, 8, 16])]
fn hazarc_store_contended(b: Bencher, threads: usize) {
    domain!(D, Membarrier, ThresholdReclamation);
    hazarc::Atomic::<Arc<_>, D>::bench_store_contended(b, threads);
}
#[divan::bench]
fn hazarc_load_sequential(b: Bencher) {
    domain!(D, Sequential, ThresholdReclamation);
    hazarc::Atomic::<Arc<_>, D>::bench_load(b, false);
}
#[divan::bench]
fn hazarc_load_transient_immediate(b: Bencher) {
    domain!(D, Sequential, Immediate);
    LoadTransient::<D>::bench_load(b, false);
}
#[divan::bench]
fn hazarc_load_immediate(b: Bencher) {
    domain!(D, Sequential, Immediate);
    hazarc::Atomic::<Arc<_>, D>::bench_load(b, false);
}
#[divan::bench]
fn hazarc_load_immediate_spin(b: Bencher) {
    domain!(D, Sequential, Immediate);
    LoadSpin::<hazarc::Atomic<Arc<_>, D>>::bench_load(b, false);
}
#[divan::bench]
fn hazarc_load_membarrier_immediate(b: Bencher) {
    domain!(D, Membarrier, Immediate);
    hazarc::Atomic::<Arc<_>, D>::bench_load(b, false);
}
#[divan::bench]
fn hazarc_load_contended_immediate(b: Bencher) {
    domain!(D, Sequential, Immediate);
    hazarc::Atomic::<Arc<_>, D>::bench_load_contended(b, false);
}
#[divan::bench(args = [0, 1, 2, 4, 8, 16])]
fn hazarc_store_immediate(b: Bencher, threads: usize) {
    domain!(D, Sequential, Immediate);
    hazarc::Atomic::<Arc<_>, D>::bench_store(b, threads);
}
#[divan::bench(args = [0, 1, 2, 4, 8, 16])]
fn hazarc_store_8_slots_immediate(b: Bencher, threads: usize) {
    domain!(D, Sequential, Immediate, 8);
    hazarc::Atomic::<Arc<_>, D>::bench_store(b, threads);
}
#[divan::bench(args = [0, 1, 2, 4, 8, 16])]
fn hazarc_store_contended_immediate(b: Bencher, threads: usize) {
    domain!(D, Sequential, Immediate);
    hazarc::Atomic::<Arc<_>, D>::bench_store_contended(b, threads);
}
#[divan::bench(args = [0, 1, 2, 4, 8, 16])]
fn hazarc_store_contended_8_slots_immediate(b: Bencher, threads: usize) {
    domain!(D, Sequential, Immediate, 8);
    hazarc::Atomic::<Arc<_>, D>::bench_store_contended(b, threads);
}

#[divan::bench(threads = [0, 1, 2, 4, 8, 16])]
fn rwlock_read(b: Bencher) {
    RwLock::bench_load(b, true);
}
#[divan::bench(threads = [0, 1, 2, 4, 8, 16])]
fn rwlock_read_spin(b: Bencher) {
    LoadSpin::<RwLock<_>>::bench_load(b, true);
}
#[divan::bench(threads = [0, 1, 2, 4, 8, 16])]
fn rwlock_read_clone(b: Bencher) {
    RwLockClone::bench_load(b, true);
}
#[divan::bench(threads = [0, 1, 2, 4, 8, 16])]
fn rwlock_read_clone_spin(b: Bencher) {
    LoadSpin::<RwLockClone<_>>::bench_load(b, true);
}
#[divan::bench(threads = [0, 1, 2, 4, 8, 16])]
fn rwlock_read_contended(b: Bencher) {
    RwLock::bench_load_contended(b, true);
}
#[divan::bench(threads = [0, 1, 2, 4, 8, 16])]
fn rwlock_read_contended_clone(b: Bencher) {
    RwLockClone::bench_load_contended(b, true);
}
#[divan::bench(args = [0, 1, 2, 4, 8, 16])]
fn rwlock_write(b: Bencher, threads: usize) {
    RwLock::bench_store(b, threads);
}
#[divan::bench(args = [0, 1, 2, 4, 8, 16])]
fn rwlock_write_contended(b: Bencher, threads: usize) {
    RwLock::bench_store_contended(b, threads);
}
#[divan::bench(args = [0, 1, 2, 4, 8, 16])]
fn rwlock_write_contended_clone(b: Bencher, threads: usize) {
    RwLockClone::bench_store_contended(b, threads);
}

fn main() {
    divan::main();
}

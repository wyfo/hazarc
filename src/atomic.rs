//! Generic atomic storage for Arc-like pointers.

use alloc::boxed::Box;
#[cfg(target_has_atomic = "ptr")]
use alloc::sync::Arc as StdArc;
use core::{fmt, marker::PhantomData, mem::ManuallyDrop, ops::Deref, ptr::NonNull};

#[allow(unused_imports)]
use crate::msrv::{prelude::*, StrictProvenance};
pub use crate::reclamation::Swapped;
use crate::{
    arc::{ArcPtr, ArcPtrExt, ArcRef, DropVTable, NonNullArcPtr},
    domain::{
        DeferredReclamation, Domain, DomainExt, DomainNodeRef, Immediate, PrivateDomainExt,
        Reclaimable, SlotRef,
    },
    loom::{
        sync::atomic::{
            fence, AtomicPtr, Ordering,
            Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst},
        },
        AtomicPtrExt,
    },
    msrv::{hint, ptr},
    reclamation::{scan_domain, Retired},
    utils::{LoadAcquire, TaggedPtr, NULL},
};

// Slot tags, see `TaggedPtr`.
/// A protected (validated or not) Arc pointer.
#[allow(dead_code)]
pub(crate) const PROTECTED: usize = 0b00;
// TODO
/// A slow-path load is pending, the payload being a generation identifying the loaded `Atomic`
/// through the node's `atomic_addr_slot`, or directly the `Atomic` address with serialized writes
/// (see [`Immediate`]).
pub(crate) const LOADING: usize = 0b01;
/// The ownership of a protected pointer has been transferred by a reclamation, with its
/// [`DropVTable`].
pub(crate) const UPGRADED: usize = 0b10;
// TODO
/// Value of a `LOADING` slot invalidated by the reclamation of a detached Arc (deferred
/// reclamation only), see `load_slow`: the `UPGRADED` tag without vtable, as `NULL` may be the
/// pointer of a helper; never ambiguous, as upgrades only happen with immediate reclamation.
pub(crate) const INVALIDATED: *mut () = 0b10 as *mut ();
/// An owned Arc pointer provided by a reclamation helping a concurrent load (immediate reclamation
/// only).
pub(crate) const OWNED: usize = 0b11;

/// An atomic storage for generic Arc-like pointers.
///
/// See [crate] documentation.
pub struct Atomic<
    A: ArcPtr,
    #[cfg(not(feature = "default-domain"))] D: Domain,
    #[cfg(feature = "default-domain")] D: Domain = crate::DefaultDomain,
> {
    ptr: AtomicPtr<()>,
    /// Invariant: covariance would allow storing an Arc with a shorter lifetime,
    /// and contravariance loading it with a longer one.
    _arc: PhantomData<fn(A) -> A>,
    _domain: PhantomData<D>,
}

// SAFETY: reclamations transfer Arcs to readers of other threads (helping, protection upgrade), so
// the Arc must be both `Send` and `Sync`, as for std `Arc`.
unsafe impl<A: ArcPtr, D: Domain> Send for Atomic<A, D> {}
// SAFETY: see above
unsafe impl<A: ArcPtr, D: Domain> Sync for Atomic<A, D> {}

impl<A: ArcPtr, D: Domain> Atomic<A, D> {
    /// Constructs a new Arc atomic storage.
    #[inline]
    pub fn new(arc: A) -> Self
    where
        A: Reclaimable<D::Reclamation>,
    {
        if D::ASYMMETRIC_BARRIERS {
            D::init_barriers();
        }
        Self {
            ptr: AtomicPtr::new(A::into_ptr(arc)),
            _arc: PhantomData,
            _domain: PhantomData,
        }
    }

    // TODO
    /// Returns the address identifying the `Atomic` in `LOADING` slots.
    #[inline(always)]
    pub(crate) fn addr(&self) -> usize {
        ptr::from_ref(&self.ptr).addr()
    }

    /// Loads a protected Arc.
    #[inline]
    pub fn load(&self) -> Guard<A, D> {
        self.load_impl(None, None, false, false)
    }

    // TODO
    /// Loads a protected Arc, for a guard expected to be dropped before the next load of the
    /// current thread.
    ///
    /// Unlike [`load`](Self::load), the protection uses a slot dedicated to transient loads, at a
    /// fixed position in the thread's node, which saves the round-robin index of
    /// [`load`](Self::load) and makes the common pattern of a short-lived guard faster. If a
    /// transient guard of the thread is still alive, nothing is wrong: the load falls back to the
    /// other slots, at the cost of a slot search; a guard held across an `.await`, or stored,
    /// should use [`load`](Self::load), as it would slow down the transient loads of every other
    /// task of the thread until its drop.
    #[inline]
    pub fn load_transient(&self) -> Guard<A, D> {
        self.load_impl(None, None, true, false)
    }

    // TODO
    /// Loads a protected Arc with a node acquired for the call, and released after it, instead of
    /// the thread-local node, so it can be called while another load of the current thread is
    /// interrupted, e.g. in a signal handler.
    ///
    /// Acquiring a node may allocate one if none is available, see
    /// [`DomainExt::preallocate_nodes`].
    ///
    /// [`DomainExt::preallocate_nodes`]: crate::domain::DomainExt::preallocate_nodes
    pub fn load_reentrant(&self) -> Guard<A, D> {
        // Released after the load, the guard keeping its slot
        let node = D::acquire_node();
        self.load_impl(None, Some(node.node_ref()), false, false)
    }

    // TODO
    /// Loads a protected Arc, from the given pointer, or from the `Atomic` if none. The node is
    /// the given one, or the thread-local one.
    #[inline(always)]
    pub(crate) fn load_impl(
        &self,
        mut ptr: Option<*mut ()>,
        node: Option<DomainNodeRef<D>>,
        transient: bool,
        into_owned: bool,
    ) -> Guard<A, D> {
        // TODO
        // A nullable Arc's pointer is loaded before getting the node, SeqCst as a null pointer is
        // returned without revalidation (nor node); a non-nullable one is loaded after it, so it
        // doesn't stay live across the node acquisition.
        if A::NULLABLE {
            ptr = ptr.or_else(|| Some(self.ptr.load(SeqCst)));
            if ptr == Some(NULL) {
                return Guard::new(NULL, None);
            }
        }
        let node = node.unwrap_or_else(D::acquired_thread_node);
        // TODO
        // Relaxed, as the pointer is revalidated after its protection
        let ptr = ptr.unwrap_or_else(|| self.ptr.load(Relaxed));
        debug_assert!(!ptr.is_null());
        debug_assert_eq!(ptr.tag(), 0, "`ArcPtr` pointers must be aligned to 4");
        if into_owned || (!transient && D::PROTECTIONS_PER_NODE == 0) {
            return self.load_with_slot(ptr, node, node.clone_slot(), node.protections());
        }
        // TODO
        // A transient load uses the transient slot, otherwise the next round-robin slot; if it is
        // occupied, e.g. by a transient guard still alive, the load falls back to the first
        // available slot.
        let slot = if transient {
            node.transient_slot()
        } else {
            node.next_slot()
        };
        // TODO
        // Read right after the slot index, adjacent in the node, so the load is not delayed by the
        // barriers below, see `Domain::DEFAULT_DOMAIN`.
        let protections = node.protections();
        // A free slot may have been released by a guard dropped in another thread. Acquire, so the
        // use of the released protection happens before the (Release) store of the new one.
        // With asymmetric barriers, it also orders the reset of the releasing flag after its set.
        if slot.load(Acquire).is_null() {
            self.load_with_slot(ptr, node, slot, protections)
        } else if transient {
            self.load_find_available_slot_transient(ptr, node)
        } else {
            self.load_find_available_slot(ptr, node)
        }
    }

    #[inline(always)]
    fn load_with_slot(
        &self,
        ptr: *mut (),
        node: DomainNodeRef<D>,
        slot: SlotRef<D>,
        protections: usize,
    ) -> Guard<A, D> {
        // Reset the releasing flag of the previous protection. It can't be reset in Guard drop,
        // because it can happen in another thread.
        if D::RELEASING_FLAG {
            slot.releasing().store(false, Relaxed);
        }
        let ptr_checked = if D::ASYMMETRIC_BARRIERS {
            // Release, so a reclamation reading this protection is synchronized with the release of the
            // previous one in `Guard::drop` (a plain store is not part of its release
            // sequence), and observes the reset releasing flag.
            slot.store(ptr, Release);
            D::light_barrier();
            // Acquire is enough, as the light barrier ensures the store-load ordering, both with
            // reclamation (paired with the heavy barrier) and with the caller's SeqCst operations.
            self.ptr.load_acquire()
        } else {
            slot.store(ptr, SeqCst);
            self.ptr.load(SeqCst)
        };
        if ptr != ptr_checked {
            return self.load_slow(ptr, node, slot);
        }
        let guard = Guard::<A, D>::new(ptr_checked, Some(slot));
        if slot == node.clone_slot() {
            return guard.clone().into();
        } else if slot != node.transient_slot() {
            // SAFETY: `slot` is one of the node's round-robin slots
            unsafe { node.set_next_slot_after(slot, protections) };
        }
        guard
    }

    #[cold]
    fn load_find_available_slot_transient(
        &self,
        ptr: *mut (),
        node: DomainNodeRef<D>,
    ) -> Guard<A, D> {
        #[cfg(feature = "tracing")]
        tracing::warn!(
            "`load_transient` called while a transient guard of the thread is still alive"
        );
        self.load_find_available_slot(ptr, node)
    }

    #[cold]
    fn load_find_available_slot(&self, ptr: *mut (), node: DomainNodeRef<D>) -> Guard<A, D> {
        let slot = (node.round_robin_slots())
            // Acquire, see `load_impl`
            .find(|slot| slot.load(Acquire).is_null())
            .unwrap_or_else(|| {
                #[cfg(feature = "tracing")]
                tracing::trace!("no slot available, the loaded Arc is cloned");
                node.clone_slot()
            });
        self.load_with_slot(ptr, node, slot, node.protections())
    }

    #[cold]
    fn load_slow(&self, ptr: *mut (), node: DomainNodeRef<D>, slot: SlotRef<D>) -> Guard<A, D> {
        let loading_ptr = if D::LOADING_GENERATION {
            // Release store, so the slot load following the acquire load in
            // `is_same_atomic_addr` cannot be stale.
            node.atomic_addr_slot().store(self.addr(), Release);
            let generation = node.next_loading_generation().get();
            // TODO
            // Steps by 4, keeping the tag bits free
            #[cfg(not(hazarc_test_generation_wrap))]
            node.next_loading_generation()
                .set(generation.wrapping_add(0b100));
            ptr::without_provenance_mut::<()>(generation).set_tag(LOADING)
        } else {
            ptr::without_provenance_mut::<()>(self.addr()).set_tag(LOADING)
        };
        // An outdated protection may have been upgraded, but the Arc could have been released and its
        // address reused in between. In that case, the upgrade must be dropped with the provided
        // vtable.
        let mut outdated_or_upgraded = ptr;
        let guard = loop {
            // With deferred reclamation, the slot is not upgraded concurrently and can be
            // overwritten (also after an invalidation, which only happens with it).
            let mut write_loading = |order| match D::DEFERRED {
                true => slot.store(loading_ptr, order),
                false => outdated_or_upgraded = slot.swap(loading_ptr, order),
            };
            let ptr_checked = if D::ASYMMETRIC_BARRIERS {
                // TODO
                // With a loading generation, Release so a scan reading LOADING observes the
                // previous `atomic_addr_slot` store. Deferred reclamation uses a store, which must
                // be Release so the previous protections on the slot still happen before this protection;
                // on the other hand, a swap of the slot extends the release sequence of the slot.
                let release = D::LOADING_GENERATION || D::DEFERRED;
                write_loading(if release { Release } else { Relaxed });
                D::light_barrier();
                self.ptr.load_acquire()
            } else {
                write_loading(SeqCst);
                self.ptr.load(SeqCst)
            };
            // Success is Relaxed, as the RMW already extends the release sequence of the slot.
            // Failure is Relaxed as it is synchronized by a fence in failure branches.
            let protected_ptr =
                match slot.compare_exchange(loading_ptr, ptr_checked, Relaxed, Relaxed) {
                    Ok(_) => ptr_checked,
                    // TODO
                    // With deferred reclamation, the load has been invalidated by the reclamation
                    // of a detached Arc (`INVALIDATED`, `UPGRADED` without vtable, as `NULL` may be
                    // a helper), so it is retried; the Acquire fence synchronizes with the
                    // invalidation, so the swap of the reclaimed Arc happens before the retried
                    // load of `self.ptr`.
                    Err(INVALIDATED) if D::DEFERRED => {
                        fence(Acquire);
                        continue;
                    }
                    // TODO
                    // With deferred reclamation, the load has been helped with a protection, the slot
                    // holding the helper's pointer, protected by the reclamation until a later one
                    // (see `help_loading_deferred`); the Acquire fence synchronizes with the help
                    // before using the Arc.
                    Err(helper_ptr) if D::DEFERRED => {
                        debug_assert_eq!(helper_ptr.tag(), 0);
                        fence(Acquire);
                        helper_ptr
                    }
                    Err(owned_ptr) => {
                        // The Acquire fence synchronizes with the ownership transfer before using
                        // the Arc.
                        fence(Acquire);
                        debug_assert_eq!(owned_ptr.tag(), OWNED);
                        // A scan never updates an OWNED slot, so it can be released with a store.
                        slot.store(NULL, Release);
                        break Guard::new(owned_ptr.unset_tag(OWNED), None);
                    }
                };
            if A::NULLABLE && protected_ptr.is_null() {
                // The slot holds `NULL`, i.e. is free.
                break Guard::<A, D>::new(NULL, None);
            }
            let guard = Guard::<A, D>::new(protected_ptr, Some(slot));
            // The clone slot must be released before releasing the upgraded pointer, as the
            // latter may reenter `load`.
            if slot == node.clone_slot() {
                break guard.clone().into();
            } else if slot != node.transient_slot() {
                // SAFETY: `slot` is one of the node's round-robin slots
                unsafe { node.set_next_slot_after(slot, node.protections()) };
            }
            break guard;
        };
        // If the generation overflows, the node must be released to avoid ABA
        // (it can't be reacquired as long as a reclamation holds a `GenerationGuard` of it).
        // The release must happen after the last slot access, as it could be
        // reacquired by another concurrent load, but before the upgraded pointer
        // release, which could reenter `load`.
        // TODO
        // A node acquired by `load_reentrant` is released at its end anyway.
        #[cfg(any(not(target_pointer_width = "64"), hazarc_test_generation_wrap))]
        if D::LOADING_GENERATION
            && node.next_loading_generation().get() == 0
            && D::thread_node() == Some(node)
        {
            D::release_thread_node();
        }
        if outdated_or_upgraded != ptr {
            // Acquire, so the ownership transfer happens before the release
            // (already done by the SeqCst swap without asymmetric barriers).
            if D::ASYMMETRIC_BARRIERS {
                fence(Acquire);
            }
            let vtable = outdated_or_upgraded
                .unset_tag(UPGRADED)
                .cast::<DropVTable>();
            // SAFETY: an upgraded slot contains a static vtable
            unsafe { ((*vtable).drop)(ptr) };
        }
        guard
    }

    /// Loads an owned Arc.
    #[inline]
    pub fn load_owned(&self) -> A {
        // SAFETY: `into_owned` loads return a guard without slot
        unsafe {
            self.load_impl(None, None, false, true)
                .into_owned_unchecked()
        }
    }

    #[cold]
    fn load_impl_cold(&self, ptr: *mut ()) -> Guard<A, D> {
        self.load_impl(Some(ptr), None, false, false)
    }

    /// Returns a reference to the cached Arc if it is up-to-date, or loads the latest Arc.
    #[inline]
    pub fn load_cached_or_reload<'a>(&self, cached: &'a A) -> CachedOrReloaded<'a, A, D> {
        let ptr = self.ptr.load(SeqCst);
        if ptr == A::as_ptr(cached) {
            CachedOrReloaded::Cached(cached)
        } else {
            CachedOrReloaded::Reloaded(self.load_impl_cold(ptr))
        }
    }

    #[cold]
    #[inline(never)]
    fn reload_cache(&self, ptr: *mut ()) -> A {
        // SAFETY: `into_owned` loads return a guard without slot
        unsafe {
            self.load_impl(Some(ptr), None, false, true)
                .into_owned_unchecked()
        }
    }

    /// Returns a reference to the cached Arc, updating it when it is outdated.
    ///
    /// See [`Cache`](crate::Cache) for a convenient wrapper around this method.
    #[inline]
    pub fn load_cached<'a>(&self, cached: &'a mut A) -> &'a A {
        let ptr = self.ptr.load(SeqCst);
        if ptr != A::as_ptr(cached) {
            *cached = self.reload_cache(ptr);
        }
        cached
    }
}

// TODO
// `D::Swapped<A>` needs the `DomainExt` bound, see `Reclamation::swap_result`.
impl<A: ArcPtr, D: DomainExt> Atomic<A, D> {
    // TODO
    /// Stores the Arc and returns the previous one.
    ///
    /// With [`Immediate`] reclamation, the previous Arc is returned as is; with asymmetric
    /// barriers, each write then executes a heavy barrier, which slows down the whole program.
    ///
    /// With a [`DeferredReclamation`], it is wrapped into a [`Swapped`], which retires it when
    /// dropped, detached from the `Atomic`: the loads concurrent with its future reclamation
    /// might be internally invalidated and retried, at most once per reclamation; see
    /// [`swap_static`](Self::swap_static) otherwise.
    #[inline]
    pub fn swap(&self, arc: A) -> D::Swapped<A> {
        let new_ptr = A::into_ptr(arc);
        let prev_ptr = unsafe { self.swap_ptr(new_ptr) };
        // SAFETY: `prev_ptr` has just been swapped out for `new_ptr`
        unsafe { D::swap_result(self, prev_ptr, new_ptr) }
    }

    // TODO
    /// Stores the Arc and returns the previous one, retired with the `Atomic` reference when
    /// dropped, so the loads concurrent with its future reclamation are helped instead of being
    /// invalidated, see [`swap`](Self::swap).
    ///
    /// The reads stay monotonic only with
    /// [`MONOTONIC_STATIC_WRITES`](DeferredReclamation::MONOTONIC_STATIC_WRITES).
    #[inline]
    pub fn swap_static<R>(this: R, arc: A) -> Swapped<A, D>
    where
        R: StableAtomicRef<Arc = A, Domain = D> + Send + Sync + 'static,
        D::Reclamation: DeferredReclamation,
    {
        let new_ptr = A::into_ptr(arc);
        let prev_ptr = unsafe { this.atomic().swap_ptr(new_ptr) };
        // SAFETY: `prev_ptr` has just been swapped out for `new_ptr`, with deferred reclamation
        unsafe { Swapped::new_static(this, prev_ptr, new_ptr) }
    }

    // TODO
    /// Stores the new Arc if the current one matches the argument.
    ///
    /// Returns the previous Arc if the store succeeds, see [`swap`](Self::swap), or loads the
    /// current Arc otherwise.
    pub fn compare_exchange<C: ArcRef<A>>(
        &self,
        current: C,
        new: A,
    ) -> Result<D::Swapped<A>, Guard<A, D>> {
        let new_ptr = A::into_ptr(new);
        let prev_ptr = unsafe { self.compare_exchange_ptr(C::as_ptr(current), new_ptr)? };
        // SAFETY: `prev_ptr` has just been swapped out for `new_ptr`
        Ok(unsafe { D::swap_result(self, prev_ptr, new_ptr) })
    }

    // TODO
    /// Stores the new Arc if the current one matches the argument, see
    /// [`compare_exchange`](Self::compare_exchange) and [`swap_static`](Self::swap_static).
    pub fn compare_exchange_static<R, C: ArcRef<A>>(
        this: R,
        current: C,
        new: A,
    ) -> Result<Swapped<A, D>, Guard<A, D>>
    where
        R: StableAtomicRef<Arc = A, Domain = D> + Send + Sync + 'static,
        D::Reclamation: DeferredReclamation,
    {
        let new_ptr = A::into_ptr(new);
        let atomic = this.atomic();
        let prev_ptr = unsafe { atomic.compare_exchange_ptr(C::as_ptr(current), new_ptr)? };
        // SAFETY: `prev_ptr` has just been swapped out for `new_ptr`, with deferred reclamation
        Ok(unsafe { Swapped::new_static(this, prev_ptr, new_ptr) })
    }

    /// Fetches the current Arc, applies a function on it and tries to store the result if
    /// the current Arc has not changed, retrying otherwise.
    ///
    /// Returns `Ok` with the previous Arc if the store succeeds, or `Err` with the current Arc
    /// if the function returns `None`.
    pub fn try_update<F: FnMut(&A) -> Option<R>, R: Into<A>>(
        &self,
        mut f: F,
    ) -> Result<D::Swapped<A>, Guard<A, D>> {
        let mut current = self.load();
        while let Some(new) = f(&current) {
            match self.compare_exchange(&*current, new.into()) {
                Ok(prev_arc) => return Ok(prev_arc),
                Err(prev_arc) => current = prev_arc,
            }
        }
        Err(current)
    }

    /// Fetches the current Arc, applies a function on it and tries to store the result if
    /// the current Arc has not changed, retrying otherwise.
    ///
    /// Returns the previous Arc.
    pub fn update<F: FnMut(&A) -> R, R: Into<A>>(&self, mut f: F) -> D::Swapped<A> {
        self.try_update(|arc| Some(f(arc))).ok().unwrap()
    }

    #[doc(hidden)]
    #[deprecated(note = "use `try_update` instead")]
    pub fn fetch_update<F: FnMut(&A) -> Option<R>, R: Into<A>>(
        &self,
        f: F,
    ) -> Result<D::Swapped<A>, Guard<A, D>> {
        self.try_update(f)
    }
}

impl<A: ArcPtr, D: Domain> Atomic<A, D> {
    // TODO
    /// Stores the Arc, dropping the previous one, see [`swap`](Self::swap).
    #[inline]
    pub fn store(&self, arc: A) {
        drop(self.swap(arc));
    }

    // TODO
    /// With asymmetric barriers, the heavy barrier ensures the store-load ordering of
    /// reclamations, both with loads and with the caller's SeqCst operations, so acquire-release
    /// is enough.
    const SWAP_ORDERING: Ordering = if D::ASYMMETRIC_BARRIERS {
        AcqRel
    } else {
        SeqCst
    };

    // TODO
    /// Swaps the stored pointer, returning the previous one.
    ///
    /// # Safety
    ///
    /// `new_ptr` must come from [`ArcPtr::into_ptr`], its ownership being transferred.
    #[inline(always)]
    pub(crate) unsafe fn swap_ptr(&self, new_ptr: *mut ()) -> *mut () {
        self.ptr.swap(new_ptr, Self::SWAP_ORDERING)
    }

    // TODO
    /// Stores the new pointer if the current one matches, returning the previous one, or drops
    /// the new pointer and loads the current Arc otherwise.
    ///
    /// # Safety
    ///
    /// `new_ptr` must come from [`ArcPtr::into_ptr`], its ownership being transferred.
    pub(crate) unsafe fn compare_exchange_ptr(
        &self,
        current: *mut (),
        new_ptr: *mut (),
    ) -> Result<*mut (), Guard<A, D>> {
        match (self.ptr).compare_exchange(current, new_ptr, Self::SWAP_ORDERING, Acquire) {
            Ok(prev_ptr) => Ok(prev_ptr),
            Err(prev_ptr) => {
                drop(unsafe { A::from_ptr(new_ptr) });
                Err(self.load_impl(Some(prev_ptr), None, false, false))
            }
        }
    }

    // TODO
    /// Takes the stored Arc, with immediate reclamation.
    ///
    /// # Safety
    ///
    /// `self` must not be reused after.
    #[inline(always)]
    unsafe fn take_inner(&mut self) -> A {
        assert!(D::IMMEDIATE);
        let ptr = self.ptr.load_mut();
        // TODO
        // A null pointer cannot be protected (and must not be scanned, as free slots are null)
        if A::NULLABLE && ptr.is_null() {
            return unsafe { A::from_ptr(NULL) };
        }
        // TODO
        // As there is no concurrent load, all protections are visible. Asymmetric barrier normally
        // requires a heavy barrier, but it is not necessary here if there is no protection.
        // Unsynchronized, stopped at the first protection, with only an equality test per slot, so the
        // slot traversal is vectorized.
        if !D::ASYMMETRIC_BARRIERS
            || scan_domain::<D>(D::PROTECTIONS_PER_NODE, false, |_, slot_ptr, _| {
                slot_ptr == ptr
            })
        {
            // TODO
            // The scan transfers the ownership to the protections. With `&mut self`, there is no
            // pending load to help, nor concurrent load to synchronize with: only the guard drops
            // of asymmetric barriers, which reset their slot with a plain store if there is no
            // ongoing reclamation, require the synchronization; otherwise, they swap their slot,
            // so the upgrade CAS is enough.
            scan_domain::<D>(
                D::PROTECTIONS_PER_NODE,
                D::ASYMMETRIC_BARRIERS,
                |slot, slot_ptr, _| {
                    if slot_ptr == ptr {
                        unsafe { Self::upgrade_protected(slot, ptr) };
                    }
                    false
                },
            );
        }
        unsafe { A::from_ptr(ptr) }
    }

    /// Consumes the atomic storage and returns the stored Arc.
    #[inline]
    pub fn into_inner<const SERIALIZED: bool>(self) -> A
    where
        D: Domain<Reclamation = Immediate<SERIALIZED>>,
    {
        // SAFETY: self is not reused after
        unsafe { ManuallyDrop::new(self).take_inner() }
    }

    // TODO
    /// With immediate reclamation, scans all the domain's slots for the previous pointer of the
    /// `Atomic`, transferring its ownership to its protections, and returns it.
    ///
    /// The scan synchronizes with the concurrent loads, and the pending slow-path loads of the
    /// `Atomic` are provided an owned pointer.
    ///
    /// The previous pointer is not scanned if it cannot be protected after being swapped out for
    /// `new_ptr`: it is `new_ptr` itself (the swap has no effect), or it is null.
    ///
    /// # Safety
    ///
    /// `prev_ptr` must have been swapped out of the `Atomic` for `new_ptr`, and is owned by the
    /// returned Arc.
    #[inline(always)]
    pub(crate) unsafe fn reclaim(&self, prev_ptr: *mut (), new_ptr: *mut ()) -> A {
        assert!(D::IMMEDIATE);
        // TODO
        // The assertion helps the compiler to optimize the null test
        // SAFETY: as per `ArcPtr::NULLABLE`
        unsafe { hint::assert_unchecked(A::NULLABLE || !prev_ptr.is_null()) };
        // TODO
        // The scan is not necessary if the previous pointer was NULL or has not been overwritten.
        if prev_ptr.is_null() || prev_ptr == new_ptr {
            // SAFETY: the reference released by the swap is owned, see the function contract
            return unsafe { A::from_ptr(prev_ptr) };
        }
        let mut helper = None;
        // TODO
        // A `move` closure capturing a reference to the helper: an owned helper (with its drop)
        // prevented the vectorization of the protection test.
        let helper = &mut helper;
        scan_domain::<D>(
            D::PROTECTIONS_PER_NODE,
            true,
            move |slot, mut slot_ptr, loading| {
                if loading.map_or(false, |loading| loading == self.addr()) {
                    slot_ptr = self.help_loading_immediate(slot, slot_ptr, helper);
                }
                // TODO
                // The value in hand is a protection of the previous pointer, which is neither null nor
                // tagged
                if slot_ptr == prev_ptr {
                    unsafe { Self::upgrade_protected(slot, prev_ptr) };
                }
                false
            },
        );
        // TODO
        // Converted after the scan, so the Arc leaks if the scan panics
        // SAFETY: the reference released by the swap is owned, see the function contract
        unsafe { A::from_ptr(prev_ptr) }
    }

    // TODO
    /// Transfers the ownership of a clone of the Arc to its protection in the slot.
    ///
    /// # Safety
    ///
    /// The pointer must be the one of an Arc of type `A`, which must not be dropped during the
    /// call.
    #[inline(always)]
    unsafe fn upgrade_protected(slot: SlotRef<D>, arc_ptr: *mut ()) {
        // TODO
        // With asymmetric barriers, a releasing protection must not be upgraded, as the slot may be
        // reset with a plain store. Acquire fence, so the releasing flag is not older than the
        // protection (the flag is reset before storing it).
        if D::ASYMMETRIC_BARRIERS {
            fence(Acquire);
            if slot.releasing().load(Relaxed) {
                return;
            }
        }
        let arc = ManuallyDrop::new(unsafe { A::from_ptr(arc_ptr) });
        let _ = arc.transfer_ownership(|arc_ptr| {
            let vtable = ptr::from_ref(A::DROP_VTABLE).cast_mut().cast::<()>();
            // TODO
            // Release, so the ownership transfer happens before the release of the pointer by the
            // protection.
            slot.compare_exchange(arc_ptr, vtable.set_tag(UPGRADED), Release, Relaxed)
        });
    }

    // TODO
    /// Provides the pending slow-path load of this `Atomic` in the `LOADING` slot, identified
    /// by [`scan_domain`], with an owned pointer of the helper (immediate reclamation).
    ///
    /// Returns the value in hand afterwards, to be tested as a protection, or `NULL` if the slot has
    /// been provided.
    #[cold]
    pub(crate) fn help_loading_immediate(
        &self,
        slot: SlotRef<D>,
        slot_ptr: *mut (),
        helper: &mut Option<Guard<A, D>>,
    ) -> *mut () {
        let owned = match helper.as_mut() {
            // TODO
            // The help happens during the scan, so a cached helper must be reloaded to be loaded
            // after the read of the slot (monotonicity), unless the writes are serialized, i.e.
            // without loading generation.
            Some(cached) if D::LOADING_GENERATION => cached.reload(self),
            _ => helper.get_or_insert_with(|| self.load()),
        };
        // TODO
        // On failure, the slow-path load may have protected the previous pointer in the meantime
        owned
            .transfer_ownership(|owned_ptr| {
                // TODO
                // Release, so the ownership transfer happens before the release of the
                // owned pointer by the loading thread.
                slot.compare_exchange(slot_ptr, owned_ptr.set_tag(OWNED), Release, Relaxed)
            })
            .map_or_else(|ptr| ptr, |_| NULL)
    }

    // TODO
    /// Provides the pending slow-path load of this `Atomic` in the `LOADING` slot, identified
    /// by [`scan_domain`], with a protection of the helper (deferred reclamation).
    ///
    /// Returns the value in hand afterwards, to be tested as a protection, i.e. the helper's pointer
    /// if the slot has been provided.
    ///
    /// The helper is loaded once, as all the slots have already been read by the scan of the
    /// reclamation. Its pointer is protected by the slot while still protected by the helper; as a
    /// scan is not a snapshot, a reclamation could visit the slot before the help and the
    /// helper's slot after its release, so a clone of the helper is retired before its release,
    /// see `HelpingVTable`.
    #[cold]
    pub(crate) fn help_loading_deferred(
        &self,
        slot: SlotRef<D>,
        slot_ptr: *mut (),
        helper: &mut Option<Guard<A, D>>,
    ) -> *mut () {
        let helper_ptr = A::as_ptr(helper.get_or_insert_with(|| self.load()));
        // TODO
        // Release, so the help happens before the use of the protection by the loading thread.
        (slot.compare_exchange(slot_ptr, helper_ptr, Release, Relaxed))
            .map_or_else(|ptr| ptr, |_| helper_ptr)
    }
}

impl<A: NonNullArcPtr, D: Domain> Atomic<Option<A>, D> {
    /// Constructs a new Arc atomic storage with `None`.
    #[inline]
    #[cfg_attr(loom, const_fn::const_fn(cfg(false)))]
    pub const fn none() -> Self
    where
        Option<A>: Reclaimable<D::Reclamation>,
    {
        Self {
            ptr: AtomicPtr::new(NULL),
            _arc: PhantomData,
            _domain: PhantomData,
        }
    }

    /// Returns `true` if the stored Arc is `None`.
    #[inline]
    pub fn is_none(&self) -> bool {
        self.ptr.load(SeqCst).is_null()
    }

    /// Loads a protected Arc, as an `Option`.
    ///
    /// See [`load`](Self::load).
    #[inline]
    pub fn load_opt(&self) -> Option<Guard<A, D>> {
        self.load().transpose()
    }
}

impl<A: ArcPtr, D: Domain> Drop for Atomic<A, D> {
    fn drop(&mut self) {
        if D::IMMEDIATE {
            // SAFETY: self is not reused after
            drop(unsafe { self.take_inner() });
        } else {
            let ptr = self.ptr.load_mut();
            if !(A::NULLABLE && ptr.is_null()) {
                // TODO
                // Retired without `Atomic`, so without requiring synchronization: with
                // `&mut self`, the previous loads happen before, so all their protections are visible
                // to an unsynchronized scan, and there is no pending load to help. A is 'static by
                // construction with a deferred reclamation, see `Reclaimable`.
                let vtable = ptr::from_ref(A::DROP_VTABLE).cast_mut();
                // SAFETY: the Arc is owned, without `Atomic`
                unsafe { Retired::<D>::new(ptr, vtable, NULL) }.retire();
            }
        }
    }
}

impl<A: ArcPtr + Default, D: Domain> Default for Atomic<A, D>
where
    A: Reclaimable<D::Reclamation>,
{
    fn default() -> Self {
        Self::new(A::default())
    }
}

impl<A: ArcPtr + fmt::Debug, D: Domain> fmt::Debug for Atomic<A, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Atomic").field(&*self.load()).finish()
    }
}

impl<A: ArcPtr, D: Domain> From<A> for Atomic<A, D>
where
    A: Reclaimable<D::Reclamation>,
{
    fn from(value: A) -> Self {
        Self::new(value)
    }
}

impl<A: NonNullArcPtr, D: Domain> From<A> for Atomic<Option<A>, D>
where
    Option<A>: Reclaimable<D::Reclamation>,
{
    fn from(value: A) -> Self {
        Some(value).into()
    }
}

#[cfg(target_has_atomic = "ptr")]
impl<T: Send + Sync, D: Domain> From<T> for Atomic<StdArc<T>, D>
where
    StdArc<T>: Reclaimable<D::Reclamation>,
{
    fn from(value: T) -> Self {
        StdArc::new(value).into()
    }
}

#[cfg(target_has_atomic = "ptr")]
impl<T: Send + Sync, D: Domain> From<T> for Atomic<Option<StdArc<T>>, D>
where
    Option<StdArc<T>>: Reclaimable<D::Reclamation>,
{
    fn from(value: T) -> Self {
        Some(StdArc::new(value)).into()
    }
}

#[cfg(target_has_atomic = "ptr")]
impl<T: Send + Sync, D: Domain> From<Option<T>> for Atomic<Option<StdArc<T>>, D>
where
    Option<StdArc<T>>: Reclaimable<D::Reclamation>,
{
    fn from(value: Option<T>) -> Self {
        value.map(StdArc::new).into()
    }
}

/// A guard of an Arc-like pointer, returned by [`Atomic::load`].
///
/// In most cases, the loaded Arc is protected and doesn't need to be cloned.
#[must_use]
pub struct Guard<
    A: ArcPtr,
    #[cfg(not(feature = "default-domain"))] D: Domain,
    #[cfg(feature = "default-domain")] D: Domain = crate::DefaultDomain,
> {
    arc: ManuallyDrop<A>,
    slot: Option<SlotRef<D>>,
}

impl<A: ArcPtr + fmt::Debug, D: Domain> fmt::Debug for Guard<A, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Guard")
            .field("arc", &self.arc)
            .field("slot", &self.slot)
            .finish()
    }
}

impl<A: ArcPtr, D: Domain> Guard<A, D> {
    #[inline(always)]
    pub(crate) fn new(ptr: *mut (), slot: Option<SlotRef<D>>) -> Self {
        let arc = ManuallyDrop::new(unsafe { A::from_ptr(ptr) });
        Self { arc, slot }
    }

    /// Convert the guard into an owned Arc.
    ///
    /// The Arc may be cloned if it was not already the case.
    #[inline]
    pub fn into_owned(self) -> A {
        if self.slot.is_none() {
            // SAFETY: the guard has no slot
            return unsafe { self.into_owned_unchecked() };
        }
        self.clone()
    }

    /// # Safety
    ///
    /// The guard must have no slot.
    #[inline(always)]
    pub(crate) unsafe fn into_owned_unchecked(self) -> A {
        debug_assert!(self.slot.is_none());
        unsafe { ManuallyDrop::take(&mut ManuallyDrop::new(self).arc) }
    }

    /// Returns `true` if the guard is outdated, i.e. the Arc currently stored in `atomic`
    /// is not the protected one.
    #[inline]
    pub fn is_outdated(&self, atomic: &Atomic<A, D>) -> bool {
        atomic.ptr.load(SeqCst) != ArcPtr::as_ptr(&*self.arc)
    }

    /// Reload the guard if it is outdated.
    #[inline]
    pub fn reload(&mut self, atomic: &Atomic<A, D>) -> &mut Self {
        let ptr = atomic.ptr.load(SeqCst);
        if ptr != ArcPtr::as_ptr(&*self.arc) {
            *self = atomic.load_impl_cold(ptr);
        }
        self
    }
}

impl<A: NonNullArcPtr, D: Domain> Guard<Option<A>, D> {
    /// Transpose a `Guard<Option<A>, D>` into an `Option<Guard<A, D>>`.
    ///
    /// This operation should be optimized out in release build.
    #[inline(always)]
    pub fn transpose(self) -> Option<Guard<A, D>> {
        let this = ManuallyDrop::new(self);
        Some(Guard::new(A::as_ptr(this.arc.as_ref()?), this.slot))
    }
}

impl<A: ArcPtr, D: Domain> Drop for Guard<A, D> {
    #[inline]
    fn drop(&mut self) {
        let ptr = A::as_ptr(&self.arc);
        if let Some(slot) = self.slot {
            // TODO
            // With deferred reclamation, a protection is never upgraded, so the slot can be reset with
            // a store. Release, so the use of the Arc happens before its drop by a reclamation
            // observing the free slot.
            if D::DEFERRED {
                slot.store(NULL, Release);
                return;
            }
            // TODO
            // With asymmetric barriers, the releasing flag of the slot is set before the light
            // barrier to make it visible from a further concurrent reclamation. A reclamation
            // seeing this flag will not try to upgrade it. If there is no reclamation ongoing
            // after the barrier, the slot can then be reset with a store, with the guarantee there
            // is no concurrent upgrade.
            // Otherwise, the slot is reset with a swap to handle concurrent upgrade.
            let slot_ptr = if D::ASYMMETRIC_BARRIERS {
                // TODO
                // Release, so a reclamation skipping the releasing protection is synchronized with its
                // use.
                // The flag is reset by the next load using the slot.
                slot.releasing().store(true, Release);
                D::light_barrier();
                if !D::state().has_ongoing_reclamations() {
                    let slot_ptr = slot.load(Relaxed);
                    // Release, so a load reusing the slot in another thread resets the releasing
                    // flag after it has been set.
                    slot.store(NULL, Release);
                    slot_ptr
                } else {
                    hint::cold_path();
                    slot.swap(NULL, Release)
                }
            } else {
                // TODO
                // Release, so the use of the Arc happens before its release, as slots are loaded
                // with SeqCst in `scan_domain`, or Relaxed followed by an acquire fence, and free
                // slots are loaded with Acquire before being reused.
                slot.swap(NULL, Release)
            };
            if slot_ptr == ptr {
                return;
            }
            debug_assert_eq!(slot_ptr.tag(), UPGRADED);
            // TODO
            // Acquire fence so the Arc clone in `reclaim` happens before the following Arc
            // drop.
            fence(Acquire);
        }
        #[cold]
        #[inline(never)]
        fn drop_arc<A>(_: A) {}
        drop_arc(unsafe { ManuallyDrop::take(&mut self.arc) });
    }
}

impl<A: ArcPtr, D: Domain> Deref for Guard<A, D> {
    type Target = A;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.arc
    }
}

// NonNullPtr bound to avoid collision with `Option::as_ref`
impl<A: NonNullArcPtr, D: Domain> AsRef<A> for Guard<A, D> {
    #[inline]
    fn as_ref(&self) -> &A {
        self
    }
}

impl<A: ArcPtr + fmt::Display, D: Domain> fmt::Display for Guard<A, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

impl<A: ArcPtr, D: Domain> From<A> for Guard<A, D> {
    #[inline]
    fn from(value: A) -> Self {
        Self {
            arc: ManuallyDrop::new(value),
            slot: None,
        }
    }
}

impl<A: NonNullArcPtr, D: Domain> From<Option<Guard<A, D>>> for Guard<Option<A>, D> {
    #[inline]
    fn from(value: Option<Guard<A, D>>) -> Self {
        match value.map(ManuallyDrop::new) {
            Some(a) => Self::new(A::as_ptr(&a.arc), a.slot),
            None => Self::new(NULL, None),
        }
    }
}

/// Result of [`Atomic::load_cached_or_reload`].
pub enum CachedOrReloaded<'a, A: ArcPtr, D: Domain> {
    /// Cache Arc.
    Cached(&'a A),
    /// Reloaded Arc.
    Reloaded(Guard<A, D>),
}

impl<A: ArcPtr + fmt::Debug, D: Domain> fmt::Debug for CachedOrReloaded<'_, A, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cached(arc) => f.debug_tuple("Cached").field(arc).finish(),
            Self::Reloaded(arc) => f.debug_tuple("Reloaded").field(arc).finish(),
        }
    }
}

impl<'a, A: NonNullArcPtr, D: Domain> CachedOrReloaded<'a, Option<A>, D> {
    /// Transpose a `CachedOrReloaded<Option<A>>` into an `Option<CacheReloaded<A>>`.
    pub fn transpose(self) -> Option<CachedOrReloaded<'a, A, D>> {
        match self {
            Self::Cached(arc) => arc.as_ref().map(CachedOrReloaded::Cached),
            Self::Reloaded(arc) => arc.transpose().map(CachedOrReloaded::Reloaded),
        }
    }
}

impl<A: ArcPtr, D: Domain> Deref for CachedOrReloaded<'_, A, D> {
    type Target = A;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Cached(arc) => arc,
            Self::Reloaded(arc) => arc,
        }
    }
}

/// A type that dereferences to an [`Atomic`].
pub trait AtomicRef {
    /// The Arc pointer stored in the `Atomic`.
    type Arc: ArcPtr;
    /// The domain of the `Atomic`.
    type Domain: Domain;
    /// Returns a reference to the `Atomic`.
    fn atomic(&self) -> &Atomic<Self::Arc, Self::Domain>;
}

impl<A: ArcPtr, D: Domain> AtomicRef for Atomic<A, D> {
    type Arc = A;
    type Domain = D;
    #[inline(always)]
    fn atomic(&self) -> &Atomic<A, D> {
        self
    }
}

impl<T: Deref> AtomicRef for T
where
    T::Target: AtomicRef,
{
    type Arc = <T::Target as AtomicRef>::Arc;
    type Domain = <T::Target as AtomicRef>::Domain;
    #[inline(always)]
    fn atomic(&self) -> &Atomic<Self::Arc, Self::Domain> {
        (**self).atomic()
    }
}

// TODO
/// An [`AtomicRef`] always referencing the same `Atomic`.
///
/// See [`StableAtomicRef`] for the ones that can be swapped.
///
/// # Safety
///
/// Consecutive calls to [`AtomicRef::atomic`] must return the same reference, and must not
/// panic.
pub unsafe trait StableAtomicRefBase: AtomicRef {}

// SAFETY: trivial
unsafe impl<A: ArcPtr, D: Domain> StableAtomicRefBase for Atomic<A, D> {}
// SAFETY: trivial
unsafe impl<A: StableAtomicRefBase + ?Sized> StableAtomicRefBase for &A {}
// SAFETY: trivial
unsafe impl<A: StableAtomicRefBase + ?Sized> StableAtomicRefBase for Box<A> {}
// SAFETY: trivial
#[cfg(target_has_atomic = "ptr")]
unsafe impl<A: StableAtomicRefBase + ?Sized> StableAtomicRefBase for StdArc<A> {}
// SAFETY: trivial
#[cfg(loom)]
unsafe impl<A: StableAtomicRefBase + ?Sized> StableAtomicRefBase for loom::sync::Arc<A> {}
// SAFETY: trivial
#[cfg(all(feature = "triomphe", not(target_pointer_width = "16")))]
unsafe impl<A: StableAtomicRefBase + ?Sized> StableAtomicRefBase for triomphe::Arc<A> {}

// TODO
/// A [`StableAtomicRefBase`] convertible into a pointer, e.g. a reference or a smart pointer, so
/// that it can be stored without allocation once erased.
///
/// # Safety
///
/// [`from_non_null`](Self::from_non_null) must restore the instance from the pointer returned by
/// [`into_non_null`](Self::into_non_null).
pub unsafe trait StableAtomicRef: StableAtomicRefBase + Sized {
    /// Converts the instance into a pointer.
    fn into_non_null(this: Self) -> NonNull<()>;

    /// Restores the instance converted by [`into_non_null`](Self::into_non_null).
    ///
    /// # Safety
    ///
    /// The pointer must come from `into_non_null`, and the instance must be restored only once.
    unsafe fn from_non_null(ptr: NonNull<()>) -> Self;
}

// SAFETY: the reference is restored from its pointer
unsafe impl<A: StableAtomicRefBase> StableAtomicRef for &A {
    #[inline(always)]
    fn into_non_null(this: Self) -> NonNull<()> {
        NonNull::from(this).cast()
    }
    #[inline(always)]
    unsafe fn from_non_null(ptr: NonNull<()>) -> Self {
        // SAFETY: see the function contract
        unsafe { ptr.cast().as_ref() }
    }
}

macro_rules! stable_atomic_ref_smart_pointer {
    ($($(#[$attr:meta])* $ptr:ty),* $(,)?) => {$(
        $(#[$attr])*
        // SAFETY: the smart pointer is restored from its pointer
        unsafe impl<A: StableAtomicRefBase> StableAtomicRef for $ptr {
            #[inline(always)]
            fn into_non_null(this: Self) -> NonNull<()> {
                // SAFETY: the pointer of a smart pointer is not null; casted with `as`, as it is
                // `*const` for Arcs and `*mut` for `Box`
                unsafe { NonNull::new_unchecked(<$ptr>::into_raw(this) as *mut ()) }
            }
            #[inline(always)]
            unsafe fn from_non_null(ptr: NonNull<()>) -> Self {
                // SAFETY: see the function contract
                unsafe { <$ptr>::from_raw(ptr.as_ptr().cast()) }
            }
        }
    )*};
}

stable_atomic_ref_smart_pointer!(
    Box<A>,
    #[cfg(target_has_atomic = "ptr")]
    StdArc<A>,
    #[cfg(loom)]
    loom::sync::Arc<A>,
    #[cfg(all(feature = "triomphe", not(target_pointer_width = "16")))]
    triomphe::Arc<A>,
);

// TODO
/// Implements [`AtomicRef`] and [`StableAtomicRefBase`] for a type, from a chain of fields
/// leading to a [`StableAtomicRefBase`].
///
/// The chain may only go through fields and built-in derefs (`&` and `Box`).
///
/// Requires Rust 1.88.
///
/// # Examples
///
/// ```rust
/// # use std::sync::Arc;
/// # use hazarc::Atomic;
/// struct Config {
///     inner: Atomic<Arc<usize>>,
/// }
/// struct Shared {
///     config: Box<Config>,
/// }
/// hazarc::atomic_ref!(Shared => config.inner: Atomic<Arc<usize>>);
///
/// struct Outer(Shared);
/// hazarc::atomic_ref!(Outer => 0: Shared);
///
/// let outer = Arc::new(Outer(Shared {
///     config: Box::new(Config {
///         inner: Atomic::from(0),
///     }),
/// }));
/// assert_eq!(**Atomic::swap_static(outer.clone(), Arc::new(1)), 0);
/// assert_eq!(**outer.0.config.inner.load(), 1);
/// ```
///
/// ```rust,compile_fail
/// # use std::sync::Arc;
/// # use hazarc::Atomic;
/// struct Config {
///     inner: Atomic<Arc<usize>>,
/// }
/// struct Shared {
///     config: Arc<Config>,
/// }
/// hazarc::atomic_ref!(Shared => config.inner: Atomic<Arc<usize>>);
/// ```
#[macro_export]
macro_rules! atomic_ref {
    ($ty:ty => $($field:tt).+ : $atomic:ty) => {
        impl $crate::atomic::AtomicRef for $ty {
            type Arc = <$atomic as $crate::atomic::AtomicRef>::Arc;
            type Domain = <$atomic as $crate::atomic::AtomicRef>::Domain;
            #[inline(always)]
            fn atomic(
                &self,
            ) -> &$crate::atomic::Atomic<Self::Arc, Self::Domain> {
                let root: *const Self = self;
                // TODO
                // A user `Deref` in the chain implicitly autorefs a raw pointer dereference, which
                // is forbidden; `cfg(true)` fails on compilers older than the lint, instead of
                // ignoring it.
                #[cfg(true)]
                #[forbid(dangerous_implicit_autorefs)]
                let field: *const $atomic = unsafe { ::core::ptr::addr_of!((*root).$($field).+) };
                <$atomic as $crate::atomic::AtomicRef>::atomic(unsafe { &*field })
            }
        }
        unsafe impl $crate::atomic::StableAtomicRefBase for $ty where
            $atomic: $crate::atomic::StableAtomicRefBase
        {
        }
    };
}

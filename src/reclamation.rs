// TODO
//! The reclamation of the Arcs swapped out of `AtomicArc`s: their scans, and the retired Arcs of a
//! [`DeferredReclamation`](crate::domain::DeferredReclamation).

use alloc::{
    alloc::{alloc, dealloc, handle_alloc_error},
    vec::Vec,
};
use core::{
    alloc::Layout, borrow::Borrow, fmt, marker::PhantomData, mem::ManuallyDrop, ops::Deref,
    ptr::NonNull,
};

#[allow(unused_imports)]
use crate::msrv::{prelude::*, StrictProvenance, VecExt};
use crate::{
    arc::{ArcPtr, ArcPtrExt, DropVTable},
    atomic::{AtomicArcPtr, StableAtomicArcRef, INVALIDATED, LOADING},
    domain::{
        private, Domain, DomainNodeRef, GenerationGuard, PrivateDomainExt, SlotRef,
        SEQ_CST_LOAD_IS_FREE,
    },
    loom::sync::atomic::{
        fence, AtomicUsize, Ordering,
        Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst},
    },
    msrv::{mem::DropGuard, ptr},
    utils::{AddrSet, AtomicThinVec, LoadAcquire, TaggedPtr, ThinVec, NULL},
};

// TODO
/// An Arc swapped out of an `AtomicArc` with a [`DeferredReclamation`], returned by
/// [`AtomicArcPtr::swap`] and the other writes, see [`Reclamation::Swapped`].
///
/// The Arc may still be borrowed by previous loads, so it is retired when dropped, its reclamation
/// being deferred and delegated to [`DomainExt::reclaim`](crate::domain::DomainExt::reclaim).
///
/// [`Reclamation::Swapped`]: crate::domain::Reclamation::Swapped
/// [`DeferredReclamation`]: crate::domain::DeferredReclamation
#[must_use = "dropping it retires the Arc, use `AtomicArcPtr::store` if it is not needed"]
pub struct Swapped<A: ArcPtr, D: Domain> {
    arc: ManuallyDrop<A>,
    // TODO
    /// See [`Retired::vtable`].
    vtable: *mut DropVTable,
    // TODO
    /// See [`Retired::atomic_arc`]; `NULL` if the Arc needs no scan before being dropped, i.e. if
    /// it is null or the Arc written by the swap.
    atomic_arc: *mut (),
    _domain: PhantomData<D>,
}

// SAFETY: the Arc is owned, as well as the `AtomicArc` reference, which is `Send + Sync`
unsafe impl<A: ArcPtr + Send, D: Domain> Send for Swapped<A, D> {}
// SAFETY: the Arc is owned, as well as the `AtomicArc` reference, which is `Send + Sync`
unsafe impl<A: ArcPtr + Sync, D: Domain> Sync for Swapped<A, D> {}

impl<A: ArcPtr, D: Domain> Swapped<A, D> {
    // TODO
    /// Whether the swapped-out Arc needs a scan before being dropped: not if it is null, or the Arc
    /// written by the swap, which is the one of the `AtomicArc`, owning another reference.
    #[inline(always)]
    fn needs_scan(prev_ptr: *mut (), new_ptr: *mut ()) -> bool {
        prev_ptr != new_ptr && !(A::NULLABLE && prev_ptr.is_null())
    }

    // TODO
    /// The swapped-out Arc, retired detached when dropped: its pending loads are invalidated.
    ///
    /// # Safety
    ///
    /// `prev_ptr` must have been swapped out of the `AtomicArc` for `new_ptr`, in a domain with
    /// a [`DeferredReclamation`](crate::domain::DeferredReclamation).
    #[inline(always)]
    pub(crate) unsafe fn new(
        atomic_arc: &AtomicArcPtr<A, D>,
        prev_ptr: *mut (),
        new_ptr: *mut (),
    ) -> Self {
        debug_assert!(D::DEFERRED);
        let atomic_arc = if Self::needs_scan(prev_ptr, new_ptr) {
            ptr::from_ref(atomic_arc).cast_mut().cast()
        } else {
            NULL
        };
        Self {
            // SAFETY: the reference released by the swap is owned, see the function contract
            arc: ManuallyDrop::new(unsafe { A::from_ptr(prev_ptr) }),
            vtable: ptr::from_ref(A::DROP_VTABLE).cast_mut(),
            atomic_arc,
            _domain: PhantomData,
        }
    }

    // TODO
    /// The swapped-out Arc, retired with the `AtomicArc` reference when dropped: its pending loads
    /// are helped.
    ///
    /// # Safety
    ///
    /// See [`Self::new`].
    #[inline(always)]
    pub(crate) unsafe fn new_static<R>(atomic_arc: R, prev_ptr: *mut (), new_ptr: *mut ()) -> Self
    where
        R: StableAtomicArcRef<Arc = A, Domain = D> + Send + Sync + 'static,
    {
        debug_assert!(D::DEFERRED);
        let (vtable, atomic_arc) = if Self::needs_scan(prev_ptr, new_ptr) {
            let vtable = ptr::from_ref(R::HELPING_VTABLE).cast::<DropVTable>();
            let atomic_arc = StableAtomicArcRef::into_non_null(atomic_arc).as_ptr();
            (vtable.cast_mut().with_flag(HELPING), atomic_arc)
        } else {
            (ptr::from_ref(A::DROP_VTABLE).cast_mut(), NULL)
        };
        Self {
            // SAFETY: the reference released by the swap is owned, see the function contract
            arc: ManuallyDrop::new(unsafe { A::from_ptr(prev_ptr) }),
            vtable,
            atomic_arc,
            _domain: PhantomData,
        }
    }
}

impl<A: ArcPtr, D: Domain> Drop for Swapped<A, D> {
    fn drop(&mut self) {
        // SAFETY: the Arc is not used after
        let arc = unsafe { ManuallyDrop::take(&mut self.arc) };
        if self.atomic_arc.is_null() {
            return drop(arc);
        }
        // TODO
        // The Arc is `'static`, as the reclamation is deferred, see `Reclaimable`
        // SAFETY: the vtable and the `AtomicArc` come from the constructors
        unsafe { Retired::<D>::new(A::into_ptr(arc), self.vtable, self.atomic_arc) }.retire();
    }
}

impl<A: ArcPtr, D: Domain> Borrow<A> for Swapped<A, D> {
    #[inline]
    fn borrow(&self) -> &A {
        &self.arc
    }
}

impl<A: ArcPtr, D: Domain> Deref for Swapped<A, D> {
    type Target = A;
    #[inline]
    fn deref(&self) -> &A {
        &self.arc
    }
}

impl<A: ArcPtr + fmt::Debug, D: Domain> fmt::Debug for Swapped<A, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Swapped").field(&*self.arc).finish()
    }
}

// TODO
/// A retired Arc, with its vtable and its `AtomicArc`.
///
/// It owns the Arc and the `AtomicArc` reference, which are only dropped explicitly, through the
/// vtable: it has no `Drop`.
pub(crate) struct Retired<D: Domain> {
    pub(crate) arc_ptr: *mut (),
    // TODO
    /// The [`DropVTable`] of the Arc, or a [`HelpingVTable`] flagged with [`HELPING`] if
    /// `atomic_arc` is a reference (the flag is ignored once `atomic_arc` is null).
    vtable: *mut DropVTable,
    // TODO
    /// `NULL` without `AtomicArc` (the Arc has been scanned), the address of the `AtomicArc` (its
    /// pending loads are invalidated, and it is never dereferenced), or the
    /// [`StableAtomicArcRef::into_non_null`] of the reference, with a [`HelpingVTable`] (its
    /// pending loads are helped).
    pub(crate) atomic_arc: *mut (),
    _domain: PhantomData<D>,
}

// SAFETY: the Arc is `Send + Sync` (`ArcPtr`), as well as the `AtomicArc` reference, see
// `AtomicArcPtr::swap_static` (an address is never dereferenced), and the retired Arcs are
// reclaimed by any thread
unsafe impl<D: Domain> Send for Retired<D> {}

impl<D: Domain> Retired<D> {
    // TODO
    /// Erases the Arc, with its vtable and its `AtomicArc`.
    ///
    /// # Safety
    ///
    /// The Arc must be owned, and `vtable` must be its `DROP_VTABLE`, or the flagged
    /// `HELPING_VTABLE` of the reference `atomic_arc`, see [`Self::vtable`] and
    /// [`Self::atomic_arc`].
    pub(crate) unsafe fn new(
        arc_ptr: *mut (),
        vtable: *mut DropVTable,
        atomic_arc: *mut (),
    ) -> Self {
        debug_assert!(!arc_ptr.is_null());
        Self {
            arc_ptr,
            vtable,
            atomic_arc,
            _domain: PhantomData,
        }
    }

    // TODO
    /// Drops the Arc, through the vtable.
    ///
    /// # Safety
    ///
    /// The Arc must be owned, and no longer borrowed.
    pub(crate) unsafe fn drop_arc(self) {
        let vtable = self.vtable.without_flag(HELPING);
        // SAFETY: the vtable is static (a `HelpingVTable` starts with the `DropVTable`), and
        // matches the Arc; see the function contract
        unsafe { ((*vtable).drop)(self.arc_ptr) };
    }

    // TODO
    /// Retires the Arc, to be reclaimed by [`RetiredList::reclaim`]: it is written in the ring of
    /// the thread-local node, see [`RetiredRing`], and the reclamation instance is notified.
    pub(crate) fn retire(self) {
        self.retire_in(D::acquired_thread_node());
        private::Reclamation::on_retire::<D>(&D::state().reclamation);
    }

    // TODO
    /// See [`retire`](Self::retire), with the thread-local node.
    #[inline(always)]
    fn retire_in(self, node: DomainNodeRef<D>) {
        // TODO
        // Relaxed, as only the owner replaces the ring; a acquired ring is still written, after the
        // entries handled by the reclamation.
        let atomic_ring = node.retired_ring();
        let ptr = atomic_ring.load(Relaxed).without_flag(ACQUIRED | NON_EMPTY);
        // SAFETY: the node's ring is only freed by its owner, or by a reclamation once replaced
        let ring = NonNull::new(ptr).map(|ring| unsafe { RetiredRing::<D>::from_raw(ring) });
        match ring.map(|ring| (ring.tail.load(Relaxed), ring)) {
            // TODO
            // Acquire, so the reads of the handled entries happen before their overwrite; a stale
            // head only underestimates the free entries. `load_acquire`, as the retire often
            // follows the swap of an `AtomicArc` (Release), see `LoadAcquire`.
            Some((tail, ring)) if tail.wrapping_sub(ring.head.load_acquire()) < ring.capacity => {
                // SAFETY: the entry is free
                unsafe { ring.entry(tail).write(self) };
                if D::ASYMMETRIC_BARRIERS {
                    // TODO
                    // Relaxed after a light barrier: the reclamation acquiring the ring executes
                    // the heavy barrier before reading its entries (synchronizing like two SeqCst
                    // fences), so if it has loaded this `tail`, it observes the entry, and the swap
                    // of the retired Arc; the light barrier keeps the entry's write before the
                    // store.
                    D::light_barrier();
                    ring.tail.store(tail.wrapping_add(1), Relaxed);
                    // TODO
                    // Dekker with the acquiring reclamation, which clears the flag, executes the
                    // heavy barrier, and reloads `tail` when releasing the ring: either the flag
                    // cleared is observed here, or the entry there. Release, so the reclamation
                    // acquiring the ring observes the entry.
                    D::light_barrier();
                    let mut current = atomic_ring.load(Relaxed);
                    if !current.has_flag(NON_EMPTY) {
                        // TODO
                        // A compare-exchange against the releasing of an acquired ring, then a
                        // store if released without the flag (an unflagged ring can't be acquired),
                        // but not if released with it (it may be acquired again)
                        if current.has_flag(ACQUIRED) {
                            let flagged = current.with_flag(NON_EMPTY);
                            if let Err(released) =
                                atomic_ring.compare_exchange(current, flagged, Release, Relaxed)
                            {
                                current = released;
                            }
                        }
                        if current == ptr {
                            // TODO
                            // The plain store breaks the release sequence of the releasing, whose
                            // `head` must be observed by the next acquiring (Relaxed load): the
                            // Acquire fence synchronizes with the releasing read above, so the
                            // store (Release) carries it to the next acquiring.
                            fence(Acquire);
                            atomic_ring.store(ptr.with_flag(NON_EMPTY), Release);
                        }
                    }
                } else {
                    // TODO
                    // Release, so the reclamation acquiring the ring observes the entry
                    ring.tail.store(tail.wrapping_add(1), Release);
                }
            }
            // SAFETY: the node is owned by the current thread, with its ring
            _ => unsafe { self.retire_full(node, ptr) },
        }
    }

    // TODO
    /// Retires the Arc when the ring of the node is full (or null), replacing it with a ring of
    /// twice its capacity holding the Arc; the swap decides who takes the entries not handled yet,
    /// see [`RetiredRing`].
    ///
    /// # Safety
    ///
    /// The node must be owned by the current thread, `ptr` being its ring, without flag.
    #[cold]
    #[inline(never)]
    unsafe fn retire_full(self, node: DomainNodeRef<D>, ptr: *mut RetiredRingHeader) {
        // SAFETY: the node's ring is only freed by its owner
        let capacity = unsafe { ptr.as_ref() }.map_or(RETIRED_CAPACITY, |ring| 2 * ring.capacity);
        let new = RetiredRing::<D>::allocate(capacity);
        // SAFETY: the new ring is owned
        unsafe { new.entry(0).write(self) };
        new.tail.store(1, Relaxed);
        // TODO
        // AcqRel: Release, so a reclamation acquiring the new ring observes it, and the one which
        // acquired the old ring observes its last entries; Acquire, so the `head` of the last
        // releasing is observed.
        let non_empty = if D::ASYMMETRIC_BARRIERS { NON_EMPTY } else { 0 };
        let old = (node.retired_ring()).swap(new.0.as_ptr().with_flag(non_empty), AcqRel);
        let Some(old) =
            NonNull::new(old.without_flag(NON_EMPTY)).filter(|_| !old.has_flag(ACQUIRED))
        else {
            return;
        };
        // SAFETY: the node's ring is only freed by its owner
        let old = unsafe { RetiredRing::<D>::from_raw(old) };
        // TODO
        // Not acquired, so owned: its entries not handled yet are moved to the new ring, published,
        // as the owner does (a reclamation may have acquired it)
        let (head, tail) = (old.head.load(Relaxed), old.tail.load(Relaxed));
        let len = tail.wrapping_sub(head);
        for i in 0..len {
            // SAFETY: the old ring is owned, and the new one has twice its capacity
            unsafe {
                ptr::copy_nonoverlapping(old.entry(head.wrapping_add(i)), new.entry(1 + i), 1);
            }
        }
        // TODO
        // Release, so the reclamation acquiring the ring observes the entries
        new.tail.store(1 + len, Release);
        // SAFETY: the old ring is owned, and no longer accessed
        unsafe { old.deallocate() };
    }
}

// TODO
/// The result of a reclamation of the retired Arcs, see [`DomainExt::reclaim`].
///
/// [`DomainExt::reclaim`]: crate::domain::DomainExt::reclaim
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReclamationResult {
    // TODO
    /// Number of reclaimed Arcs.
    pub reclaimed: usize,
    // TODO
    /// Number of Arcs still retired, as reported by the reclamation, see
    /// [`DeferredReclamation::on_reclaim`]: by default, the ones kept for the next reclamation,
    /// e.g. still borrowed.
    ///
    /// [`DeferredReclamation::on_reclaim`]: crate::domain::DeferredReclamation::on_reclaim
    pub remaining: usize,
    // TODO
    /// Whether the scan of the domain's slots was synchronized with the concurrent loads (a heavy
    /// barrier with asymmetric barriers), i.e. whether some newly retired Arcs were acquired, or
    /// some entries of replaced rings were taken: the still borrowed ones alone are reclaimed
    /// without synchronization.
    pub synchronized: bool,
}

// TODO
/// Flag of a node's ring pointer, when the ring has been acquired by a reclamation, see
/// [`RetiredRing`].
pub(crate) const ACQUIRED: usize = 0b1;

// TODO
/// Flag of a node's ring pointer, with asymmetric barriers only, when the ring may have entries to
/// reclaim: set by the owner after a retire if missing, cleared by the acquiring of the ring; only
/// a flagged ring is acquired, see [`RetiredRing`].
pub(crate) const NON_EMPTY: usize = 0b10;

// TODO
/// Header of a [`RetiredRing`], followed by its entries.
// Aligned to 4, so the pointer has room for both flags, even on 16-bit targets
#[repr(C, align(4))]
pub(crate) struct RetiredRingHeader {
    // TODO
    /// Consumer index (wrapping), stored by a reclamation before releasing the ring (Release),
    /// loaded by the owner (Acquire) before overwriting the handled entries.
    head: AtomicUsize,
    // TODO
    /// Producer index (wrapping), stored by the owner (Release) after writing an entry.
    tail: AtomicUsize,
    // TODO
    /// A power of 2, the entry of an index being at `index & (capacity - 1)`.
    capacity: usize,
}

impl RetiredRingHeader {
    // TODO
    /// Returns whether the ring has no entry to handle.
    ///
    /// Only meaningful without owner nor reclamation, e.g. at the list's deallocation.
    pub(crate) fn is_empty(&self) -> bool {
        self.head.load(Relaxed) == self.tail.load(Relaxed)
    }
}

// TODO
/// A handle on a ring of retired Arcs, a [`RetiredRingHeader`] followed by its entries; neither
/// `Copy` nor `Drop`, the ring being deallocated explicitly, see [`deallocate`](Self::deallocate).
///
/// Each node holds the ring of the Arcs retired by its owner, see [`Retired::retire`], a
/// single-producer queue: the owner writes the entries at `tail`, while a reclamation acquires the
/// ring, flagging the node's pointer with [`ACQUIRED`] (so one at a time), handles `[head, tail)`,
/// `tail` being loaded before its synchronization, advances `head` and releases the ring, see the
/// drop of [`AcquiredRing`]. A full ring is replaced by its owner with a swap of the node's
/// pointer, which decides who takes the entries not handled yet: the owner if the ring is not
/// acquired, copying them to the new ring, otherwise the acquiring reclamation, which pushes them
/// to the remaining Arcs of the domain when its releasing fails, and frees the ring. A stuck
/// reclamation holds the entries of its acquired ring until the owner fills it.
///
/// With asymmetric barriers, so that the reclamations don't acquire (two RMWs) the empty rings of
/// the nodes that don't retire, only the rings flagged with [`NON_EMPTY`] are acquired: the
/// acquiring clears the flag, and the owner sets it after a retire if missing, after the light
/// barrier (a store, as an unflagged ring can't be acquired, or a compare-exchange against the
/// releasing of an acquired ring). The releasing reloads `tail` after the heavy barrier of the
/// reclamation, and flags the ring if it moved: either the owner observes the flag cleared, or the
/// reclamation observes the entry, so no entry is hidden. Without asymmetric barriers, it would
/// cost a SeqCst fence per retire, so every ring is acquired instead.
pub(crate) struct RetiredRing<D: Domain>(NonNull<RetiredRingHeader>, PhantomData<D>);

impl<D: Domain> RetiredRing<D> {
    // TODO
    /// Layout of a ring with the given capacity, and the offset of its entries.
    fn layout(capacity: usize) -> (Layout, usize) {
        let entries = Layout::array::<Retired<D>>(capacity).expect("capacity overflow");
        let (layout, offset) =
            (Layout::new::<RetiredRingHeader>().extend(entries)).expect("capacity overflow");
        (layout.pad_to_align(), offset)
    }

    // TODO
    /// Allocates an empty ring with the given capacity, a power of 2.
    fn allocate(capacity: usize) -> Self {
        debug_assert!(capacity.is_power_of_two());
        let (layout, _) = Self::layout(capacity);
        // SAFETY: the layout is not zero-sized, as it has a header
        let Some(header) = NonNull::new(unsafe { alloc(layout) }.cast::<RetiredRingHeader>())
        else {
            handle_alloc_error(layout);
        };
        // SAFETY: the header is allocated, and not referenced elsewhere
        unsafe {
            header.as_ptr().write(RetiredRingHeader {
                head: AtomicUsize::new(0),
                tail: AtomicUsize::new(0),
                capacity,
            });
        }
        Self(header, PhantomData)
    }

    // TODO
    /// Returns a handle on the ring.
    ///
    /// # Safety
    ///
    /// The ring must have been allocated with `D`, and must stay allocated while the handle is
    /// used.
    pub(crate) unsafe fn from_raw(header: NonNull<RetiredRingHeader>) -> Self {
        Self(header, PhantomData)
    }

    // TODO
    /// Deallocates the ring, without dropping its entries.
    ///
    /// # Safety
    ///
    /// The ring must no longer be accessed, through any handle.
    pub(crate) unsafe fn deallocate(self) {
        let (layout, _) = Self::layout(self.capacity);
        // SAFETY: see the function contract
        unsafe {
            ptr::drop_in_place(self.0.as_ptr());
            dealloc(self.0.as_ptr().cast(), layout);
        }
    }

    // TODO
    /// Returns the pointer to the entry of the index.
    fn entry(&self, index: usize) -> *mut Retired<D> {
        // SAFETY: the ring is allocated with `D`, see `from_raw`; the offset doesn't depend on the
        // capacity, and the masked index is in bounds
        unsafe {
            let entries = self.0.as_ptr().cast::<u8>().add(Self::layout(0).1);
            entries
                .cast::<Retired<D>>()
                .add(index & (self.capacity - 1))
        }
    }
}

impl<D: Domain> Deref for RetiredRing<D> {
    type Target = RetiredRingHeader;

    fn deref(&self) -> &Self::Target {
        // SAFETY: the ring is allocated, see `from_raw`
        unsafe { self.0.as_ref() }
    }
}

// TODO
/// Initial capacity of the ring of a node, allocated at its first retire, a power of 2; a full
/// ring is replaced with one of twice the capacity (16, 32, etc., as a vector). Fixed for now, see
/// the runtime capacities in `IDEAS.md`.
const RETIRED_CAPACITY: usize = 8;

// TODO
/// A ring acquired by a reclamation, iterating over its entries `[head, tail)` to handle;
/// released when dropped.
struct AcquiredRing<D: Domain> {
    node: DomainNodeRef<D>,
    // TODO
    /// Taken by the drop, to deallocate the ring if replaced by its owner.
    ring: ManuallyDrop<RetiredRing<D>>,
    // TODO
    /// The next entry to handle, advanced by the iteration, and stored in the ring when released:
    /// the entries not handled (e.g. on unwind) stay in the ring.
    head: usize,
    // TODO
    /// The end of the entries to handle, loaded at the acquiring.
    tail: usize,
}

// TODO
/// Takes the entries `[head, tail)`, advancing `head` as they are taken.
impl<D: Domain> Iterator for AcquiredRing<D> {
    type Item = Retired<D>;

    fn next(&mut self) -> Option<Retired<D>> {
        if self.head == self.tail {
            return None;
        }
        let head = self.head;
        self.head = head.wrapping_add(1);
        // SAFETY: the entries `[head, tail)` are written, owned by the reclamation, not
        // overwritten before the releasing, and each one is taken once
        Some(unsafe { self.ring.entry(head).read() })
    }
}

// TODO
/// Acquires the node's ring, if not already acquired, and flagged with [`NON_EMPTY`] with
/// asymmetric barriers (any ring otherwise), clearing the flag, see [`RetiredRing`]; without
/// asymmetric barriers, an empty ring is released right away, so it is neither iterated nor kept
/// acquired for nothing.
fn acquire_ring<D: Domain>(node: DomainNodeRef<D>) -> Option<AcquiredRing<D>> {
    let atomic_ring = node.retired_ring();
    let mut ptr = atomic_ring.load(Relaxed);
    // TODO
    // Acquire, so the ring published by the owner is observed, as well as the `head` of the last
    // releasing
    let ring = loop {
        // TODO
        // With asymmetric barriers, only an unacquired ring flagged with `NON_EMPTY` (never null,
        // as only a ring is flagged); otherwise any unacquired non-null ring
        let ring = if D::ASYMMETRIC_BARRIERS {
            (ptr.tag() == NON_EMPTY).then(|| ptr.without_flag(NON_EMPTY))?
        } else {
            (!ptr.is_null() && !ptr.has_flag(ACQUIRED)).then_some(ptr)?
        };
        let acquired = ring.set_tag(ACQUIRED);
        match atomic_ring.compare_exchange_weak(ptr, acquired, Acquire, Relaxed) {
            // SAFETY: an acquirable ring is not null, and is not freed before its releasing
            Ok(_) => break unsafe { RetiredRing::from_raw(NonNull::new_unchecked(ring)) },
            Err(p) => ptr = p,
        }
    };
    let acquired = AcquiredRing {
        node,
        // TODO
        // Relaxed, as only written by the reclamations, the last one observed by the acquire
        head: ring.head.load(Relaxed),
        // TODO
        // Acquire, so the entries written before are observed (with asymmetric barriers, by the
        // heavy barrier of the reclamation instead, see `Retired::retire`)
        tail: ring.tail.load(Acquire),
        ring: ManuallyDrop::new(ring),
    };
    // TODO
    // Not with asymmetric barriers: the releasing must reload `tail` after the heavy barrier of
    // the reclamation, see `Retired::retire`
    (D::ASYMMETRIC_BARRIERS || acquired.head != acquired.tail).then_some(acquired)
}

// TODO
/// Releases the ring, storing the `head` advanced by the taken entries, and flagging it with
/// [`NON_EMPTY`] if some entries have been written since its acquiring (asymmetric barriers only);
/// if the owner has replaced it, the entries not taken are pushed to the remaining Arcs of the
/// domain (not counted again), and the ring is freed.
impl<D: Domain> Drop for AcquiredRing<D> {
    fn drop(&mut self) {
        let (node, ring, head, tail) = (self.node, &*self.ring, self.head, self.tail);
        ring.head.store(head, Relaxed);
        // TODO
        // Release, so the owner observes `head`, the reads of the entries happening before their
        // overwrite; Acquire on failure, so the last entries written by the owner before its swap
        // are observed.
        // TODO
        // With asymmetric barriers, `tail` is reloaded after the heavy barrier of the reclamation,
        // see `Retired::retire`: if it moved, the ring is flagged; the flag set by the owner
        // meanwhile is kept (a failed compare-exchange, retried).
        let atomic_ring = node.retired_ring();
        let non_empty = if D::ASYMMETRIC_BARRIERS && ring.tail.load(Relaxed) != tail {
            NON_EMPTY
        } else {
            0
        };
        let mut acquired = ring.0.as_ptr().with_flag(ACQUIRED);
        loop {
            let released = acquired.without_flag(ACQUIRED).with_flag(non_empty);
            match atomic_ring.compare_exchange(acquired, released, Release, Acquire) {
                Ok(_) => return,
                Err(p) if p == ring.0.as_ptr().with_flag(ACQUIRED | NON_EMPTY) => acquired = p,
                Err(_) => break,
            }
        }
        // TODO
        // The entries not taken are pushed to the remaining Arcs of the domain, tagged as needing
        // a synchronized reclamation, as written after the acquiring; already counted.
        let mut entries = ThinVec::new();
        let mut index = head;
        while index != ring.tail.load(Relaxed) {
            // SAFETY: the ring is replaced, so owned, with its entries after `head` written
            entries.push(unsafe { ring.entry(index).read() });
            index = index.wrapping_add(1);
        }
        if !entries.is_empty() {
            let remaining = &D::state().retired_list().remaining;
            remaining.merge(entries, REQUIRES_SYNCHRONIZATION);
        }
        // SAFETY: the ring is owned, and no longer accessed; the handle is not used after
        unsafe { ManuallyDrop::take(&mut self.ring).deallocate() };
    }
}

// TODO
/// Scans all the domain's slots, synchronized with the concurrent loads (store-load ordering with
/// the preceding swap, by a barrier or SeqCst slot loads) if `synchronize` is true.
// TODO
/// Each slot is visited with its loaded value and, in a node with a `LOADING` slot, a
/// [`LoadingAddr`] of its pending load, identified by [`loading_atomic_arc`]: a pending load must
/// be handled before testing the value in hand afterwards as a borrow, the identification possibly
/// reloading it. No `LoadingAddr` means no
/// pending load, an unidentified one, or no synchronization: pending loads are only identified by
/// synchronized scans, and a slot becoming `LOADING` after the pre-pass is not identified either.
///
/// Without synchronization, the visitor returns whether the slot is found, e.g. borrowed, and the
/// scan stops after the first node with a found slot, returning whether a slot has been found.
/// With synchronization, the scan is always complete, as all the pending loads must be handled:
/// the visitor's result is ignored, and the scan returns `false`. A complete scan ends with an
/// acquire fence, so the borrow releases observed happen before the scan's end.
#[inline(always)]
pub(crate) fn scan_domain<D: Domain>(
    synchronize: bool,
    mut visitor: impl FnMut(SlotRef<D>, *mut (), Option<LoadingAddr<D>>) -> bool,
) -> bool {
    // TODO
    // With asymmetric barriers and immediate reclamation, the heavy barrier is executed after
    // having registered an ongoing reclamation until the end of the scan. A guard drop with no
    // ongoing reclamation can then reset its slot with a plain store, as the scan of all
    // subsequent reclamations will observe the slot's releasing flag, while the upgrades of the
    // previous ones are visible.
    let mut _guard = None;
    if synchronize {
        if D::ASYMMETRIC_BARRIERS {
            if D::RELEASING_FLAG {
                _guard = Some(D::state().ongoing_reclamation_guard());
            }
            D::heavy_barrier();
        } else if !SEQ_CST_LOAD_IS_FREE {
            // TODO
            // The SeqCst fence allows relaxing the slot loads while preserving the Dekker
            // algorithm of slot reservation.
            fence(SeqCst);
        }
    }
    for node in D::state().nodes() {
        // TODO
        // With synchronization, i.e. `LOADING` handling, the slots of a node are ORed first, so a
        // node without used slot is skipped, and the `LOADING` handling is skipped in a node
        // without `LOADING`, leaving only the borrow test. The decision is taken on a first read of
        // the slots, which the visit reloads: a slot becoming `LOADING` in between is not handled,
        // which is equivalent to a visit at the first read, after the synchronization too; the
        // reloaded value is still tested as a borrow.
        if synchronize {
            // TODO
            // With asymmetric barriers, or without `SEQ_CST_LOAD_IS_FREE`, the scan starts with a
            // store-load barrier (the heavy barrier or a SeqCst fence), so its slot loads can be
            // relaxed; otherwise, the store-load ordering is provided by SeqCst slot loads.
            let ordering = if D::ASYMMETRIC_BARRIERS || !SEQ_CST_LOAD_IS_FREE {
                Relaxed
            } else {
                SeqCst
            };
            let mut all_slot_bits = 0;
            for slot in node.borrow_slots() {
                all_slot_bits |= slot.load(ordering).addr();
            }
            if all_slot_bits == 0 {
                continue;
            } else if all_slot_bits & LOADING == 0 {
                // TODO
                // `LOADING` (`10`) and `OWNED` (`11`) are the only tags with this bit, as the
                // pointers are aligned to 4.
                for slot in node.borrow_slots() {
                    visitor(slot, slot.load(ordering), None);
                }
            } else {
                for slot in node.borrow_slots() {
                    let mut slot_ptr = slot.load(ordering);
                    let loading = loading_atomic_arc(node, slot, &mut slot_ptr, ordering);
                    visitor(slot, slot_ptr, loading);
                }
            }
        } else {
            // TODO
            // Without synchronization, the slots are only tested for borrows, whose releases are
            // synchronized by the final fence.
            let mut found = false;
            for slot in node.borrow_slots() {
                found |= visitor(slot, slot.load(Relaxed), None);
            }
            // TODO
            // Checked once per node, so the slot traversal is not interrupted (and can be
            // vectorized). No acquire fence: the found Arc(s) will not be accessed or dropped
            // before a new scan.
            if found {
                return true;
            }
        }
    }
    // TODO
    // Acquire fence, so borrow releases observed by relaxed slot loads or by compare-exchange
    // failures happen before the Arc(s) are reclaimed (the deferred helping of
    // `help_pending_loads` happens after it, so it has its own fence).
    fence(Acquire);
    false
}

// TODO
/// The `AtomicArc` address of a pending load, identified by a synchronized scan, see
/// [`loading_atomic_arc`], with the [`GenerationGuard`] of its node.
pub(crate) struct LoadingAddr<D: Domain> {
    addr: usize,
    _guard: GenerationGuard<D>,
}

impl<D: Domain> LoadingAddr<D> {
    #[inline(always)]
    fn new(addr: usize, guard: GenerationGuard<D>) -> Self {
        debug_assert_ne!(addr, 0);
        Self {
            addr,
            _guard: guard,
        }
    }
}

impl<D: Domain> PartialEq<usize> for LoadingAddr<D> {
    #[inline(always)]
    fn eq(&self, other: &usize) -> bool {
        self.addr == *other
    }
}

// TODO
/// Returns the [`LoadingAddr`] of the pending load of the slot, or `None` if the slot is not
/// `LOADING`, or if a load without serialized writes cannot be identified anymore.
///
/// Such a load is identified by the node's `atomic_arc_slot`, then the slot is reloaded
/// in `slot_ptr`: if unchanged, `atomic_arc_slot` is the one of the generation; otherwise, the
/// pending load may have completed by a borrow of a swapped out Arc, while `atomic_arc_slot` may
/// come from a following load of another `AtomicArc`, so the reloaded value is in hand.
///
/// Only called by synchronized scans, the slot having been loaded with `ordering`, the one of the
/// scan, see [`scan_domain`].
fn loading_atomic_arc<D: Domain>(
    node: DomainNodeRef<D>,
    slot: SlotRef<D>,
    slot_ptr: &mut *mut (),
    ordering: Ordering,
) -> Option<LoadingAddr<D>> {
    if slot_ptr.tag() != LOADING {
        return None;
    }
    let guard = GenerationGuard::new(node);
    if !D::LOADING_GENERATION {
        return Some(LoadingAddr::new(slot_ptr.unset_tag(LOADING).addr(), guard));
    }
    let relaxed = ordering == Relaxed;
    // TODO
    // The value loaded before the creation of the guard may come from a previous owner of the
    // node, whose generation the current owner could write again for another load after an
    // overflow: the slot is reloaded, and the identification only relies on the reloaded value,
    // see `GenerationGuard::new`. If it changed, the pending load read first has completed, or a new
    // one, missed by the first read, will observe the swap preceding the scan: no help needed.
    #[cfg(any(not(target_pointer_width = "64"), hazarc_test_generation_wrap))]
    {
        let prev_slot_ptr = *slot_ptr;
        // TODO
        // Not part of the store-load ordering with loads, see the reload below.
        *slot_ptr = slot.load(if relaxed { Relaxed } else { Acquire });
        if *slot_ptr != prev_slot_ptr {
            return None;
        }
    }
    // TODO
    // With Relaxed scan ordering, Acquire fence, so `atomic_arc_slot` stored before the
    // `LOADING` value (Release) is observed, as well as the loads of the `AtomicArc` preceding
    // it (for the monotonicity of the helping value).
    if relaxed {
        fence(Acquire);
    }
    // TODO
    // Acquire load synchronizes with the release store in `load_slow`, so the following slot
    // reload cannot be stale. Otherwise, it would be possible to reload the same generation while
    // the `atomic_arc_slot` would come from a future load of another `AtomicArc`.
    let atomic_arc_slot = node.atomic_arc_slot().load(Acquire);
    let prev_slot_ptr = *slot_ptr;
    // TODO
    // Not part of the store-load ordering with loads, only Acquire to synchronize with
    // a borrow release, which the final Acquire fence does with relaxed scan ordering.
    *slot_ptr = slot.load(if relaxed { Relaxed } else { Acquire });
    if *slot_ptr != prev_slot_ptr {
        return None;
    }
    Some(LoadingAddr::new(atomic_arc_slot, guard))
}

// TODO
/// A pending load, identified by the reclamation scan, see [`loading_atomic_arc`].
struct PendingLoad<D: Domain> {
    // TODO
    /// The address of the loaded `AtomicArc`, released with the pending load.
    loading: LoadingAddr<D>,
    slot: SlotRef<D>,
    // TODO
    /// The `LOADING` value of the slot.
    slot_ptr: *mut (),
}

// TODO
/// Helps the pending loads of the `AtomicArc` at `addr` with `help`, which returns the value in
/// hand afterwards, removes them from `pending`, and adds these values to `borrows`; `help` is
/// dropped at the end, with what it owns.
///
/// It must be called before testing for borrows any retired Arc of the same `AtomicArc`: a pending
/// load may have completed with a borrow of one of them. Helping all the pending loads of an
/// `AtomicArc` at its first retired Arc met is enough, as a pending load can only borrow an Arc of
/// the `AtomicArc` it loads, and the retired Arcs without `AtomicArc` have been scanned, or come
/// from a dropped `AtomicArc`.
///
/// The slots must not have been deallocated, see [`RetiredList::reclaim`].
fn help_pending_loads<D: Domain>(
    pending: &mut Vec<PendingLoad<D>>,
    addr: usize,
    borrows: &mut AddrSet,
    mut help: impl FnMut(PendingLoad<D>) -> *mut (),
) {
    let pending_count = pending.len();
    for load in pending.extract_if(.., |load| load.loading == addr) {
        borrows.push(help(load));
    }
    if pending.len() != pending_count {
        // TODO
        // Acquire fence, so the borrow releases observed by failed compare-exchanges (Relaxed)
        // happen before the Arc is reclaimed: the final fence of the scan precedes the helping.
        fence(Acquire);
        borrows.prepare_lookup();
    }
}

// TODO
/// Invalidates the pending loads of a detached `AtomicArc`, see [`help_pending_loads`].
#[cold]
fn invalidate_pending_loads<D: Domain>(
    pending: &mut Vec<PendingLoad<D>>,
    addr: usize,
    borrows: &mut AddrSet,
) {
    help_pending_loads(pending, addr, borrows, |load| {
        // TODO
        // The pending load is invalidated (`INVALIDATED`), so it is retried, see `load_slow`.
        // Release, so the swap of the retired Arc happens before the retried load of the
        // `AtomicArc` (Acquire fence after its failed compare-exchange).
        (load.slot)
            .compare_exchange(load.slot_ptr, INVALIDATED, Release, Relaxed)
            .map_or_else(|ptr| ptr, |_| NULL)
    });
}

// TODO
/// The retired Arcs of a domain which are not in the rings of its nodes, see [`RetiredRing`].
#[derive(Debug)]
pub(crate) struct RetiredList<D: Domain> {
    // TODO
    /// The retired Arcs left by the reclamations, taken by the next one: the still borrowed ones,
    /// the clones of the helpers, and the entries of the rings replaced by their owner while
    /// acquired; a reclamation storing its own merges the ones already stored, if any. Tagged with
    /// [`REQUIRES_SYNCHRONIZATION`] if some entries of replaced rings are not yet scanned.
    remaining: AtomicThinVec<Retired<D>>,
}

// TODO
/// Tag of [`RetiredList::remaining`] when a synchronized reclamation is needed.
const REQUIRES_SYNCHRONIZATION: usize = 0b1;

impl<D: Domain> RetiredList<D> {
    #[cfg_attr(loom, const_fn::const_fn(cfg(false)))]
    pub(crate) const fn new() -> Self {
        Self {
            remaining: AtomicThinVec::new(),
        }
    }

    // TODO
    /// Returns whether there is no retired Arc to reclaim, neither still borrowed, nor in the
    /// rings: flagged with [`NON_EMPTY`] with asymmetric barriers, acquired and tested otherwise
    /// (an acquired one counts as empty, as its entries are being reclaimed).
    pub(crate) fn is_empty(&self) -> bool {
        self.remaining.is_empty()
            && D::state().nodes().all(|node| {
                if D::ASYMMETRIC_BARRIERS {
                    let ring = node.retired_ring().load(Relaxed);
                    !ring.has_flag(NON_EMPTY) || ring.has_flag(ACQUIRED)
                } else {
                    acquire_ring(node).is_none()
                }
            })
    }

    // TODO
    /// Acquires the rings of the nodes, scans the domain's slots, drops the Arcs which are not
    /// borrowed, and keeps the others with the remaining Arcs.
    pub(crate) fn reclaim(&self) -> ReclamationResult {
        let mut acquired = Vec::new();
        for node in D::state().nodes() {
            if let Some(ring) = acquire_ring(node) {
                acquired.push(ring);
            }
        }
        // TODO
        // The remaining Arcs are stored back when dropped, also on unwind (e.g. a panicking drop
        // of a reclaimed Arc), so they are always consistent; without tag, as scanned below.
        let (remaining, tag) = self.remaining.take();
        let mut remaining = DropGuard::new(remaining, |vec| self.remaining.merge(vec, 0));
        // TODO
        // Avoids the scan when there is nothing to reclaim
        // TODO
        // Synchronized if some Arcs have been retired since the last reclamation (wyfo, as folly,
        // only the ones retired by the drop of their `AtomicArc` and the clones of the helpers
        // don't need it), including the entries of replaced rings; not for the still borrowed
        // ones only, which have been scanned.
        // An acquired ring has entries: without asymmetric barriers, the empty ones are released
        // by `acquire_ring`; with them, an acquired ring was flagged, so it has entries, except a
        // spurious flag, and the synchronization is also needed for the flag's Dekker, see
        // `Retired::retire`.
        let synchronized = !acquired.is_empty() || tag & REQUIRES_SYNCHRONIZATION != 0;
        if !synchronized && remaining.is_empty() {
            return ReclamationResult::default();
        }
        // TODO
        // The swap retiring an Arc, and its scan if any, happen before the acquire of its ring
        // (release-acquire on the tail; with asymmetric barriers, before the heavy barrier below,
        // see `Retired::retire`), so a borrow observed by the scan is also observed in
        // the slots loaded after, or its release, and no new borrow of the retired Arc can be
        // validated. Without scan, the pointer swap happens before the acquire, so the
        // synchronization below plays the role of the swap's one, and the pending loads of the
        // `AtomicArc` are helped or invalidated.
        let mut borrows = AddrSet::new();
        let mut pending = Vec::new();
        // TODO
        // All the non-null values are pushed, as testing the tag of every slot is measurably
        // slower than a rare tagged value (`LOADING`, `OWNED`) in the borrows, which never matches
        // a retired pointer (neither null nor tagged).
        scan_domain::<D>(synchronized, |slot, slot_ptr, loading| {
            // TODO
            // The pending load is recorded, to be helped or invalidated by `help_pending_loads`
            // before the retired Arcs of its `AtomicArc` are tested
            if let Some(loading) = loading {
                pending.push(PendingLoad {
                    loading,
                    slot,
                    slot_ptr,
                });
            }
            // TODO
            // The value in hand afterwards
            borrows.push(slot_ptr);
            false
        });
        borrows.prepare_lookup();
        // TODO
        // The clones of the helpers, pushed to the remaining Arcs at the end, see
        // `HelpingVTable::help_pending_loads`
        let mut clones = Vec::new();
        // TODO
        // All the slots have been loaded after the acquires, followed by an acquire fence. Returns
        // whether the Arc is still borrowed, dropping the `AtomicArc` reference in both cases (the
        // field is reset); the Arc is dropped by the caller otherwise, once taken out of its ring,
        // so a panicking drop leaves the rings consistent.
        let mut is_borrowed = |retired: &mut Retired<D>| {
            if let Some(atomic_arc) = NonNull::new(retired.atomic_arc) {
                retired.atomic_arc = NULL;
                if retired.vtable.has_flag(HELPING) {
                    // TODO
                    // The helping drops the `AtomicArc` reference, even without pending load, as
                    // it must not be kept alive while the Arc is borrowed
                    let vtable = retired.vtable.without_flag(HELPING);
                    let helping_vtable = vtable.cast::<HelpingVTable<D>>();
                    // SAFETY: the reference is owned, and matches the vtable; the nodes are not
                    // deallocated
                    let clone = unsafe {
                        ((*helping_vtable).help_pending_loads)(
                            atomic_arc,
                            &mut pending,
                            &mut borrows,
                        )
                    };
                    if !clone.is_null() {
                        // SAFETY: the clone is owned, of the same Arc type, whose `DropVTable`
                        // starts the `HelpingVTable`
                        clones.push(unsafe { Retired::new(clone, vtable, NULL) });
                    }
                } else if !pending.is_empty() {
                    let addr = atomic_arc.as_ptr().addr();
                    invalidate_pending_loads(&mut pending, addr, &mut borrows);
                }
            }
            borrows.contains(retired.arc_ptr)
        };
        let mut reclaimed = 0;
        let mut drop_retired = |retired: Retired<D>| {
            // SAFETY: the retired Arc is owned, and no longer borrowed
            unsafe { retired.drop_arc() };
            reclaimed += 1;
        };
        // TODO
        // The still borrowed Arcs are kept, without `AtomicArc`; the others are removed before
        // being dropped. The entries not taken from the acquired rings on unwind stay in them,
        // released by their drop.
        for retired in remaining.extract_if(|retired| !is_borrowed(retired)) {
            drop_retired(retired);
        }
        for ring in acquired {
            for mut retired in ring {
                if is_borrowed(&mut retired) {
                    remaining.push(retired);
                } else {
                    drop_retired(retired);
                }
            }
        }
        // TODO
        // Counted as retired, see `Retired::retire`
        for clone in clones {
            remaining.push(clone);
            private::Reclamation::on_retire::<D>(&D::state().reclamation);
        }
        ReclamationResult {
            reclaimed,
            remaining: remaining.len(),
            synchronized,
        }
    }
}

// TODO
/// Flag of [`Retired::vtable`] when it is a [`HelpingVTable`]; vtables are aligned to 4.
const HELPING: usize = 0b1;

// TODO
/// Vtable of a retired Arc whose `AtomicArc` reference is kept to help its pending loads: the
/// [`DropVTable`] of the Arc, extended; `repr(C)`, so a pointer to it is also a pointer to its
/// `DropVTable`, see [`Retired::drop_arc`].
#[repr(C)]
struct HelpingVTable<D: Domain> {
    drop: DropVTable,
    // TODO
    /// Helps the pending loads of the `AtomicArc` reference with [`help_pending_loads`], then drops
    /// the reference; returns the pointer of a clone of the helper, or null, see below.
    help_pending_loads: unsafe fn(NonNull<()>, &mut Vec<PendingLoad<D>>, &mut AddrSet) -> *mut (),
}

// TODO
/// [`HelpingVTable`] of a [`StableAtomicArcRef`].
trait HelpingVTableExt: StableAtomicArcRef {
    const HELPING_VTABLE: &'static HelpingVTable<Self::Domain> = &HelpingVTable {
        drop: DropVTable {
            drop: <Self::Arc as ArcPtrExt>::DROP_VTABLE.drop,
        },
        help_pending_loads: |atomic_arc, pending, borrows| {
            // SAFETY: the pointer comes from `into_non_null`, and is restored once
            let atomic_arc = unsafe { <Self as StableAtomicArcRef>::from_non_null(atomic_arc) };
            let addr = atomic_arc.atomic_arc().addr();
            let mut helper = None;
            let helper_mut = &mut helper;
            // TODO
            // The reference is moved into the closure, so it is dropped at the end of
            // `help_pending_loads`
            help_pending_loads(pending, addr, borrows, move |load| {
                (atomic_arc.atomic_arc()).help_loading_deferred(
                    load.slot,
                    load.slot_ptr,
                    helper_mut,
                )
            });
            // TODO
            // The helper's pointer may have been moved to helped slots, where it is only protected
            // by the helper, so a clone is returned before its release, to be kept with the
            // remaining Arcs. The clone keeps the Arc alive until a reclamation testing it, which
            // observes the helped slots (the help happens before the store of the remaining Arcs,
            // which happens before their take), so it needs no synchronization, without
            // `AtomicArc`. A null helper has nothing to protect.
            match helper {
                Some(helper) if !<Self::Arc as ArcPtr>::as_ptr(&helper).is_null() => {
                    ArcPtr::into_ptr(Self::Arc::clone(&helper))
                }
                _ => NULL,
            }
        },
    };
}

impl<A: StableAtomicArcRef> HelpingVTableExt for A {}

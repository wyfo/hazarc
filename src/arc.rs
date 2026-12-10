//! Generic traits for Arc-like pointer types.

#[cfg(target_has_atomic = "ptr")]
use alloc::sync::Arc as StdArc;
#[cfg(all(target_has_atomic = "ptr", target_pointer_width = "64"))]
use alloc::sync::Weak;
use core::{mem, mem::ManuallyDrop, ops::Deref, pin::Pin, ptr};

#[allow(unused_imports)]
use crate::msrv::{hint, ResultExt, StrictProvenance};
#[allow(unused_imports)]
use crate::utils::TaggedPtr;
use crate::{atomic::Guard, domain::Domain, utils::NULL};

/// An Arc-like pointer.
///
/// # Safety
///
/// Implementors must have the same semantics as [`StdArc`]. The pointer returned by
/// [`into_ptr`](Self::into_ptr)/[`as_ptr`](Self::as_ptr) must be aligned to 4 and not be null
/// unless [`NULLABLE`](Self::NULLABLE) is set to true.
///
/// Two `ArcPtr` instances must not return the same pointer if they don't hold the same kind of
/// reference. In particular, the trait cannot be implemented by both strong `Arc` and `Weak`
/// references if they both return the same pointer. On the other hand, wrappers like `Option<Arc>`
/// or `Pin<Arc>` can coexist with `Arc`.
pub unsafe trait ArcPtr: Clone + Send + Sync {
    /// Whether this pointer type may be null.
    const NULLABLE: bool = false;
    /// Constructs an Arc pointer from a raw pointer.
    ///
    /// # Safety
    ///
    /// The pointer must have been obtained from [`into_ptr`](Self::into_ptr)
    /// or [`as_ptr`](Self::as_ptr), and the reference count must be greater
    /// than or equal to 1.
    unsafe fn from_ptr(ptr: *mut ()) -> Self;
    /// Consumes the Arc pointer, returning the wrapped pointer.
    #[allow(clippy::wrong_self_convention)]
    fn into_ptr(arc: Self) -> *mut ();
    /// Returns the wrapped pointer without consuming the Arc pointer.
    #[allow(clippy::wrong_self_convention)]
    fn as_ptr(arc: &Self) -> *mut ();
}

/// Type-erased drop function of an [`ArcPtr`] type.
///
/// There is an interleaving where a pointer loaded by an `Atomic` can be upgraded by another
/// `Atomic`, while the Arc has been reallocated in between, with possibly a different type,
/// or mutably borrowed.
///
/// As a consequence, the loaded pointer cannot be used for a protection, and must be dropped. As its
/// exact type cannot be known, its destructor must be passed with the upgrade.
///
/// Wrapping the drop function pointer in a vtable ensures the required alignment.
#[repr(align(4))]
pub(crate) struct DropVTable {
    pub(crate) drop: unsafe fn(*mut ()),
}

pub(crate) trait ArcPtrExt: ArcPtr {
    const DROP_VTABLE: &'static DropVTable = &DropVTable {
        drop: |ptr| {
            drop(unsafe { Self::from_ptr(ptr) });
        },
    };

    /// Clones the Arc and tries transferring the new reference ownership with the given operation.
    ///
    /// The clone's pointer is passed to the operation, and the clone is dropped if it returns
    /// `Err`.
    fn transfer_ownership<T, E>(&self, f: impl FnOnce(*mut ()) -> Result<T, E>) -> Result<T, E> {
        let clone = self.clone();
        f(Self::as_ptr(self)).inspect(|_| mem::forget(clone))
    }
}

impl<A: ArcPtr> ArcPtrExt for A {}

unsafe impl<A: NonNullArcPtr> ArcPtr for Option<A> {
    const NULLABLE: bool = true;
    #[inline(always)]
    unsafe fn from_ptr(ptr: *mut ()) -> Self {
        // SAFETY: same function contract
        (!ptr.is_null()).then(|| unsafe { A::from_ptr(ptr) })
    }
    #[inline(always)]
    fn into_ptr(arc: Self) -> *mut () {
        arc.map_or(NULL, A::into_ptr)
    }
    #[inline(always)]
    fn as_ptr(arc: &Self) -> *mut () {
        arc.as_ref().map_or(NULL, A::as_ptr)
    }
}

unsafe impl<A: ArcPtr + Deref> ArcPtr for Pin<A> {
    #[inline(always)]
    unsafe fn from_ptr(ptr: *mut ()) -> Self {
        unsafe { Pin::new_unchecked(A::from_ptr(ptr)) }
    }
    #[inline(always)]
    fn into_ptr(arc: Self) -> *mut () {
        unsafe { A::into_ptr(Pin::into_inner_unchecked(arc)) }
    }
    #[inline(always)]
    fn as_ptr(arc: &Self) -> *mut () {
        unsafe {
            let arc = ManuallyDrop::new(Pin::into_inner_unchecked(ptr::read(arc)));
            A::as_ptr(&arc)
        }
    }
}

#[cfg(all(target_has_atomic = "ptr", not(target_pointer_width = "16")))]
unsafe impl<T: Send + Sync> ArcPtr for StdArc<T> {
    #[inline(always)]
    unsafe fn from_ptr(ptr: *mut ()) -> Self {
        unsafe { StdArc::from_raw(ptr.cast()) }
    }
    #[inline(always)]
    fn into_ptr(arc: Self) -> *mut () {
        StdArc::into_raw(arc).cast_mut().cast()
    }
    #[inline(always)]
    fn as_ptr(arc: &Self) -> *mut () {
        StdArc::as_ptr(arc).cast_mut().cast()
    }
}

/// Tag of [`Weak`] pointers, so a protection of a `Weak` is never mistaken for a protection of an
/// `Arc` of the same allocation (and conversely), which would upgrade it with the wrong kind of
/// reference.
#[cfg(all(target_has_atomic = "ptr", target_pointer_width = "64"))]
const WEAK_TAG: usize = 0b100;

#[cfg(all(target_has_atomic = "ptr", target_pointer_width = "64"))]
unsafe impl<T: Send + Sync> ArcPtr for Weak<T> {
    const NULLABLE: bool = true;
    #[inline(always)]
    unsafe fn from_ptr(ptr: *mut ()) -> Self {
        if ptr.is_null() {
            return Weak::new();
        }
        unsafe { Weak::from_raw(ptr.without_flag(WEAK_TAG).cast()) }
    }
    #[inline(always)]
    fn into_ptr(arc: Self) -> *mut () {
        let ptr = <Self as ArcPtr>::as_ptr(&arc);
        mem::forget(arc);
        ptr
    }
    #[inline(always)]
    fn as_ptr(arc: &Self) -> *mut () {
        // `Weak::new()` has a dangling pointer, normalized to null.
        if Weak::ptr_eq(arc, &Weak::new()) {
            return NULL;
        }
        let ptr = Weak::as_ptr(arc).cast_mut().cast::<()>();
        // The allocation holds `usize` reference counts, so the pointer is aligned to 8.
        debug_assert!(!ptr.has_flag(WEAK_TAG));
        ptr.with_flag(WEAK_TAG)
    }
}

#[cfg(loom)]
unsafe impl<T: Send + Sync> ArcPtr for loom::sync::Arc<T> {
    #[inline(always)]
    unsafe fn from_ptr(ptr: *mut ()) -> Self {
        unsafe { loom::sync::Arc::from_raw(ptr.cast()) }
    }
    #[inline(always)]
    fn into_ptr(arc: Self) -> *mut () {
        loom::sync::Arc::into_raw(arc).cast_mut().cast()
    }
    #[inline(always)]
    fn as_ptr(arc: &Self) -> *mut () {
        loom::sync::Arc::as_ptr(arc).cast_mut().cast()
    }
}

#[cfg(loom)]
unsafe impl<T: Send + Sync> NonNullArcPtr for loom::sync::Arc<T> {}

#[cfg(all(feature = "triomphe", not(target_pointer_width = "16")))]
unsafe impl<T: Send + Sync> ArcPtr for triomphe::Arc<T> {
    #[inline(always)]
    unsafe fn from_ptr(ptr: *mut ()) -> Self {
        unsafe { triomphe::Arc::from_raw(ptr.cast()) }
    }
    #[inline(always)]
    fn into_ptr(arc: Self) -> *mut () {
        triomphe::Arc::into_raw(arc).cast_mut().cast()
    }
    #[inline(always)]
    fn as_ptr(arc: &Self) -> *mut () {
        triomphe::Arc::as_ptr(arc).cast_mut().cast()
    }
}

// TODO
// SAFETY: `ThinArc` pointers point to triomphe's `repr(C)` `ArcInner`, whose first field is an
// `AtomicUsize` reference count, so they are aligned to at least `align_of::<usize>()`, i.e. 4 on
// non-16-bit targets.
#[cfg(all(feature = "triomphe", not(target_pointer_width = "16")))]
unsafe impl<H: Send + Sync, T: Send + Sync> ArcPtr for triomphe::ThinArc<H, T> {
    #[inline(always)]
    unsafe fn from_ptr(ptr: *mut ()) -> Self {
        unsafe { triomphe::ThinArc::from_raw(ptr.cast_const().cast()) }
    }
    #[inline(always)]
    fn into_ptr(arc: Self) -> *mut () {
        triomphe::ThinArc::into_raw(arc).cast_mut().cast()
    }
    #[inline(always)]
    fn as_ptr(arc: &Self) -> *mut () {
        triomphe::ThinArc::as_ptr(arc).cast_mut().cast()
    }
}

/// An [`ArcPtr`] whose underlying pointer is never null.
///
/// # Safety
///
/// [`ArcPtr::NULLABLE`] must be `false`.
pub unsafe trait NonNullArcPtr: ArcPtr {}

unsafe impl<A: NonNullArcPtr + Deref> NonNullArcPtr for Pin<A> {}

#[cfg(target_has_atomic = "ptr")]
unsafe impl<T: Send + Sync> NonNullArcPtr for StdArc<T> {}

#[cfg(all(feature = "triomphe", not(target_pointer_width = "16")))]
unsafe impl<T: Send + Sync> NonNullArcPtr for triomphe::Arc<T> {}

#[cfg(all(feature = "triomphe", not(target_pointer_width = "16")))]
unsafe impl<H: Send + Sync, T: Send + Sync> NonNullArcPtr for triomphe::ThinArc<H, T> {}

// TODO
/// A reference to an [`ArcPtr`].
///
/// This trait exists to allow `Option<&A>` to be used when `&Option<A>` would be expected,
/// e.g. [`Atomic::compare_exchange`](crate::atomic::Atomic::compare_exchange).
pub trait ArcRef<A: ArcPtr> {
    /// Returns a pointer of the referenced [`ArcPtr`].
    #[allow(clippy::wrong_self_convention)]
    fn as_ptr(this: Self) -> *mut ();
}

impl<A: ArcPtr> ArcRef<A> for &A {
    fn as_ptr(this: Self) -> *mut () {
        <A as ArcPtr>::as_ptr(this)
    }
}

impl<A: NonNullArcPtr> ArcRef<Option<A>> for &A {
    fn as_ptr(this: Self) -> *mut () {
        <A as ArcPtr>::as_ptr(this)
    }
}

impl<A: NonNullArcPtr> ArcRef<Option<A>> for Option<&A> {
    fn as_ptr(this: Self) -> *mut () {
        this.map_or(NULL, A::as_ptr)
    }
}

impl<A: ArcPtr, D: Domain> ArcRef<A> for &Guard<A, D> {
    fn as_ptr(this: Self) -> *mut () {
        ArcRef::as_ptr(&**this)
    }
}

impl<A: NonNullArcPtr, D: Domain> ArcRef<Option<A>> for Option<&Guard<A, D>> {
    fn as_ptr(this: Self) -> *mut () {
        ArcRef::as_ptr(this.map(AsRef::as_ref))
    }
}

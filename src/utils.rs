use alloc::{
    alloc::{alloc, dealloc, handle_alloc_error, realloc},
    boxed::Box,
    vec::Vec,
};
use core::{
    alloc::Layout,
    fmt,
    future::Future,
    iter,
    marker::PhantomData,
    mem::{ManuallyDrop, MaybeUninit},
    pin::Pin,
    ptr::NonNull,
    slice,
    task::{Context, Poll, RawWaker, RawWakerVTable, Waker},
};

#[allow(unused_imports)]
use crate::msrv::{prelude::*, NonNullExt, StrictProvenance};
use crate::{
    loom::sync::atomic::{
        fence, AtomicPtr, AtomicUsize,
        Ordering::{Acquire, Relaxed, Release},
    },
    msrv::{mem::DropGuard, ptr},
};

pub const NULL: *mut () = ptr::null_mut();

// TODO
/// Pointer tags are stored in the 2 LSBs (`ArcPtr` pointers are aligned to 4).
pub(crate) const TAG_MASK: usize = 0b11;

pub(crate) trait TaggedPtr: Sized + Copy {
    fn tag(self) -> usize;
    fn set_tag(self, tag: usize) -> Self;
    fn unset_tag(self, tag: usize) -> Self;
    fn with_flag(self, flag: usize) -> Self;
    fn without_flag(self, flag: usize) -> Self;
    fn has_flag(self, flag: usize) -> bool;
    #[inline(always)]
    fn strip_flag(self, flag: usize) -> Option<Self> {
        self.has_flag(flag).then(|| self.without_flag(flag))
    }
}
impl<T> TaggedPtr for *mut T {
    #[inline(always)]
    fn tag(self) -> usize {
        self.addr() & TAG_MASK
    }
    #[inline(always)]
    fn set_tag(self, tag: usize) -> Self {
        debug_assert_eq!(self.tag(), 0);
        self.map_addr(|addr| addr + tag)
    }
    #[inline(always)]
    fn unset_tag(self, tag: usize) -> Self {
        debug_assert_eq!(self.tag(), tag);
        self.map_addr(|addr| addr - tag)
    }
    #[inline(always)]
    fn with_flag(self, flag: usize) -> Self {
        self.map_addr(|addr| addr | flag)
    }
    #[inline(always)]
    fn without_flag(self, flag: usize) -> Self {
        self.map_addr(|addr| addr & !flag)
    }
    #[inline(always)]
    fn has_flag(self, flag: usize) -> bool {
        self.addr() & flag != 0
    }
}

// TODO
/// Runs the function when the returned guard is dropped, including on unwinding.
pub(crate) fn defer(f: impl FnOnce()) -> impl Drop {
    DropGuard::new((), move |_| f())
}

// TODO
/// Acquire load, typically following a Release store or RMW whose store-load ordering is not
/// needed (left to the asymmetric barriers, or not required at all).
///
/// On AArch64 without `rcpc`, `load(Acquire)` is an `ldar`, which waits for the earlier `stlr`
/// (store buffer drain), whereas `load(Relaxed)` + `fence(Acquire)` (`ldr; dmb ishld`) doesn't
/// order it, like the `ldapr` of `rcpc`; it is otherwise strictly stronger than `load(Acquire)`.
pub(crate) trait LoadAcquire {
    type Value;
    fn load_acquire(&self) -> Self::Value;
}

macro_rules! impl_load_acquire {
    ($([$($generic:tt)*] $atomic:ty => $value:ty),* $(,)?) => {$(
        impl<$($generic)*> LoadAcquire for $atomic {
            type Value = $value;
            #[inline(always)]
            fn load_acquire(&self) -> Self::Value {
                if cfg!(all(target_arch = "aarch64", not(target_feature = "rcpc"))) {
                    let value = self.load(Relaxed);
                    fence(Acquire);
                    value
                } else {
                    self.load(Acquire)
                }
            }
        }
    )*};
}
impl_load_acquire!([] AtomicUsize => usize, [T] AtomicPtr<T> => *mut T);

// TODO
/// Aborts, with the given message, if the counter is about to overflow.
///
/// The abort is in a cold function, so the check is the only code inlined.
macro_rules! abort_before_overflow {
    ($n:expr, $msg:literal) => {
        $crate::utils::abort_before_overflow!($n, $msg, usize::MAX / 2)
    };
    ($n:expr, $msg:literal, $max:expr) => {
        if $n > $max {
            #[cold]
            #[inline(never)]
            fn abort() -> ! {
                // TODO
                // Panicking while panicking aborts
                let _guard = $crate::utils::defer(|| panic!("panic in drop"));
                panic!(concat!($msg, "; abort"));
            }
            abort();
        }
    };
}
pub(crate) use abort_before_overflow;

// TODO
/// Asserts at compile time (post-monomorphization) a condition on a const generic parameter,
/// e.g. `assert_const!(N as usize > 0, "message")`, as `const { assert!(..) }` needs 1.79.
#[cfg(feature = "default-domain")]
macro_rules! assert_const {
    ($x:ident as $ty:ident $($tt:tt)*) => {{
        struct AssertConst<const $x: $ty>;
        impl<const $x: $ty> AssertConst<$x> {
            const ASSERT: () = assert!($x $($tt)*);
        }
        AssertConst::<$x>::ASSERT
    }};
}
#[cfg(feature = "default-domain")]
pub(crate) use assert_const;

// TODO
/// Also the threshold between linear and binary search in [`AddrSet::contains`]: measured,
/// `binary_search` starts to beat `contains` between 32 and 64 addresses.
const INLINE_CAPACITY: usize = 32;

// TODO
/// Pointer addresses, stored inline, or in a `Vec` when there are more than `INLINE_CAPACITY`.
///
/// Addresses are stored instead of pointers, as `slice::contains` is specialized for integers
/// (chunked, unrolled, and vectorized on targets comparing 64-bit integers, e.g. AArch64 or x86-64
/// with SSE4.1); provenance is not needed, the addresses are only compared.
// Only used on the stack, to avoid allocating for a few pointers
#[allow(clippy::large_enum_variant)]
pub(crate) enum AddrSet {
    Inline([MaybeUninit<usize>; INLINE_CAPACITY], usize),
    Heap(Vec<usize>),
}

impl AddrSet {
    pub(crate) fn new() -> Self {
        Self::Inline([MaybeUninit::uninit(); INLINE_CAPACITY], 0)
    }

    // TODO
    /// Returns the initialized inline addresses.
    fn inline(&self) -> &[usize] {
        match self {
            Self::Inline(addrs, len) => unsafe {
                slice::from_raw_parts(addrs.as_ptr().cast(), *len)
            },
            Self::Heap(_) => unreachable!(),
        }
    }

    // TODO
    /// Pushes the pointer, unless it is null.
    // `#[inline]` is needed to be inlined in the generic `RetiredList::reclaim`,
    // monomorphized in the domain's crate
    #[inline(always)]
    pub(crate) fn push(&mut self, ptr: *mut ()) {
        match self {
            _ if ptr.is_null() => {}
            Self::Inline(addrs, len) if *len < INLINE_CAPACITY => {
                addrs[*len] = MaybeUninit::new(ptr.addr());
                *len += 1;
            }
            Self::Inline(..) => self.push_to_heap(ptr),
            Self::Heap(vec) => vec.push(ptr.addr()),
        }
    }

    // TODO
    /// Moves the full inline addresses to the heap, then pushes the pointer.
    #[cold]
    #[inline(never)]
    fn push_to_heap(&mut self, ptr: *mut ()) {
        let mut vec = Vec::with_capacity(2 * INLINE_CAPACITY);
        vec.extend_from_slice(self.inline());
        vec.push(ptr.addr());
        *self = Self::Heap(vec);
    }

    // TODO
    /// Must be called before [`Self::contains`]; sorts the heap addresses for binary search.
    #[inline]
    pub(crate) fn prepare_lookup(&mut self) {
        if let Self::Heap(vec) = self {
            vec.sort_unstable();
        }
    }

    // TODO
    /// Linear search inline, binary search on the heap, see [`INLINE_CAPACITY`].
    ///
    /// [`Self::prepare_lookup`] must have been called after the last push.
    #[inline]
    pub(crate) fn contains(&self, ptr: *mut ()) -> bool {
        match self {
            Self::Inline(..) => self.inline().contains(&ptr.addr()),
            Self::Heap(vec) => vec.binary_search(&ptr.addr()).is_ok(),
        }
    }
}

// TODO
/// A type-erased `Fn() -> R + Send + Sync + 'static`, stored in place if it fits in a pointer,
/// otherwise in a box.
pub(crate) struct ErasedFn<R> {
    // TODO
    /// The function if it fits, otherwise the pointer to its box.
    data: MaybeUninit<*mut ()>,
    // TODO
    /// Calls the function stored in `data`, whether in place or boxed.
    call: unsafe fn(*const MaybeUninit<*mut ()>) -> R,
    // TODO
    /// Drops the function stored in `data`, whether in place or boxed.
    drop: unsafe fn(*mut MaybeUninit<*mut ()>),
}

// SAFETY: the erased function is `Send + Sync`, see `ErasedFn::new`
unsafe impl<R> Send for ErasedFn<R> {}
// SAFETY: see above
unsafe impl<R> Sync for ErasedFn<R> {}

impl<R> ErasedFn<R> {
    pub(crate) fn new<F: Fn() -> R + Send + Sync + 'static>(f: F) -> Self {
        if size_of::<F>() <= size_of::<*mut ()>() && align_of::<F>() <= align_of::<*mut ()>() {
            let mut data = MaybeUninit::<*mut ()>::uninit();
            // SAFETY: `F` fits in `data`
            unsafe { data.as_mut_ptr().cast::<F>().write(f) };
            Self {
                data,
                // SAFETY: `F` is written in place
                call: |data| unsafe { (*data.cast::<F>())() },
                // SAFETY: `F` is written in place
                drop: |data| unsafe { data.cast::<F>().drop_in_place() },
            }
        } else {
            Self {
                data: MaybeUninit::new(Box::into_raw(Box::new(f)).cast()),
                // SAFETY: the pointer to the box of `F` is written
                call: |data| unsafe { (*(*data).assume_init().cast::<F>())() },
                // SAFETY: the pointer to the box of `F` is written
                drop: |data| drop(unsafe { Box::from_raw((*data).assume_init().cast::<F>()) }),
            }
        }
    }

    // TODO
    /// Calls the function, in place.
    pub(crate) fn call(&self) -> R {
        // SAFETY: `call` matches `data`, see `new`
        unsafe { (self.call)(&self.data) }
    }
}

impl<R> Drop for ErasedFn<R> {
    fn drop(&mut self) {
        // SAFETY: `drop` matches `data`, see `new`
        unsafe { (self.drop)(&mut self.data) }
    }
}

// TODO
/// `futures::FutureExt::now_or_never`: polls the future once, with a noop waker.
pub(crate) trait FutureExt: Future + Sized {
    fn now_or_never(mut self) -> Option<Self::Output> {
        // MSRV 1.85: core::task::Waker::noop
        const fn noop_waker() -> RawWaker {
            RawWaker::new(
                ptr::null(),
                &RawWakerVTable::new(|_| noop_waker(), |_| (), |_| (), |_| ()),
            )
        }
        // SAFETY: trivial noop waker
        let waker = unsafe { Waker::from_raw(noop_waker()) };
        // MSRV 1.68: core::pin::pin!
        // SAFETY: the future is never moved
        match unsafe { Pin::new_unchecked(&mut self) }.poll(&mut Context::from_waker(&waker)) {
            Poll::Ready(output) => Some(output),
            Poll::Pending => None,
        }
    }
}

impl<F: Future> FutureExt for F {}

// TODO
/// Header of a [`ThinVec`], followed by its items.
#[derive(Clone, Copy)]
struct ThinVecHeader {
    len: usize,
    capacity: usize,
}

// TODO
/// A vector stored in a single allocation, a header followed by its items, so that its handle is a
/// thin pointer, e.g. in an `AtomicPtr`, see [`AtomicThinVec`].
///
/// An empty vector created by [`new`](Self::new) is not allocated: it points to a static header,
/// with a null capacity, which is never written nor deallocated.
pub(crate) struct ThinVec<T> {
    header: NonNull<ThinVecHeader>,
    _marker: PhantomData<T>,
}

impl<T> ThinVec<T> {
    // TODO
    /// Layout of a vector with the given capacity, and the offset of its items, which doesn't
    /// depend on the capacity.
    fn layout(capacity: usize) -> (Layout, usize) {
        let items = Layout::array::<T>(capacity).expect("capacity overflow");
        let (layout, offset) =
            (Layout::new::<ThinVecHeader>().extend(items)).expect("capacity overflow");
        (layout.pad_to_align(), offset)
    }

    // TODO
    /// Returns an empty vector, without allocation, see [`ThinVec`].
    pub(crate) fn new() -> Self {
        static EMPTY: ThinVecHeader = ThinVecHeader {
            len: 0,
            capacity: 0,
        };
        Self {
            header: NonNull::from(&EMPTY),
            _marker: PhantomData,
        }
    }

    fn header(&self) -> ThinVecHeader {
        // SAFETY: the vector is owned
        *unsafe { self.header.as_ref() }
    }

    pub(crate) fn len(&self) -> usize {
        self.header().len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // TODO
    /// Returns the pointer to the item of the index.
    ///
    /// # Safety
    ///
    /// The vector must be allocated, i.e. with a non-null capacity, and the index must be in the
    /// capacity, or equal to it.
    unsafe fn get(&self, index: usize) -> *mut T {
        // SAFETY: see the function contract
        unsafe {
            let items = self.header.as_ptr().cast::<u8>().add(Self::layout(0).1);
            items.cast::<T>().add(index)
        }
    }

    // TODO
    /// Sets the length.
    ///
    /// # Safety
    ///
    /// The vector must be allocated, and its items `[0, len)` initialized, and owned by the
    /// vector.
    unsafe fn set_len(&mut self, len: usize) {
        // SAFETY: the vector is owned
        unsafe { (*self.header.as_ptr()).len = len };
    }

    // TODO
    /// Reallocates the vector, doubling its capacity (or more), if it can't hold `additional` more
    /// items; an unallocated vector is allocated.
    fn reserve(&mut self, additional: usize) {
        let ThinVecHeader { len, capacity } = self.header();
        let required = len.checked_add(additional).expect("capacity overflow");
        if required <= capacity {
            return;
        }
        let new_capacity = required.max(2 * capacity);
        let (layout, new_layout) = (Self::layout(capacity).0, Self::layout(new_capacity).0);
        // SAFETY: the vector is owned, allocated with `layout` unless it has the static header
        // (null capacity), and its items keep their offsets with a larger capacity
        unsafe {
            let ptr = if capacity == 0 {
                alloc(new_layout)
            } else {
                realloc(self.header.as_ptr().cast(), layout, new_layout.size())
            };
            self.header =
                NonNull::new(ptr.cast()).unwrap_or_else(|| handle_alloc_error(new_layout));
            self.header.write(ThinVecHeader {
                len,
                capacity: new_capacity,
            });
        }
    }

    // TODO
    /// Appends an item, reallocating the vector if full.
    pub(crate) fn push(&mut self, value: T) {
        self.reserve(1);
        let len = self.len();
        // SAFETY: the vector is allocated, and the item is in the capacity, and not initialized
        unsafe {
            self.get(len).write(value);
            self.set_len(len + 1);
        }
    }

    // TODO
    /// Moves the items of `other` to the end of the vector, and deallocates `other`.
    fn merge(&mut self, mut other: Self) {
        let (len, other_len) = (self.len(), other.len());
        // TODO
        // `other` may have the static header of an empty vector, which is never written
        if other_len == 0 {
            return;
        }
        self.reserve(other_len);
        // SAFETY: both vectors are allocated; the items of `other` are moved, so its length is
        // reset; the items `[len, len + other_len)` are in the capacity, and not initialized
        unsafe {
            other.set_len(0);
            ptr::copy_nonoverlapping(other.get(0), self.get(len), other_len);
            self.set_len(len + other_len);
        }
    }

    // TODO
    /// Removes the item of the index, replaced by the last one.
    ///
    /// # Safety
    ///
    /// The index must be in bounds.
    unsafe fn swap_remove(&mut self, index: usize) -> T {
        let len = self.len();
        // SAFETY: the item is moved out, then replaced by the last one, which is no longer counted
        unsafe {
            let value = self.get(index).read();
            ptr::copy(self.get(len - 1), self.get(index), 1);
            self.set_len(len - 1);
            value
        }
    }

    // TODO
    /// Returns an iterator removing and yielding the items matching `filter`, each one being
    /// removed (by swapping the last item in, so the order is not kept) before being yielded; the
    /// items not reached by the iterator are kept.
    pub(crate) fn extract_if<'a>(
        &'a mut self,
        mut filter: impl FnMut(&mut T) -> bool + 'a,
    ) -> impl Iterator<Item = T> + 'a {
        let mut index = 0;
        iter::from_fn(move || {
            while index < self.len() {
                // SAFETY: the index is in bounds, and the item initialized
                if filter(unsafe { &mut *self.get(index) }) {
                    // SAFETY: the index is in bounds; the next call tests the same index
                    return Some(unsafe { self.swap_remove(index) });
                }
                index += 1;
            }
            None
        })
    }
}

impl<T> Drop for ThinVec<T> {
    fn drop(&mut self) {
        let ThinVecHeader { len, capacity } = self.header();
        if capacity == 0 {
            return;
        }
        // SAFETY: the vector is owned, allocated, its items `[0, len)` initialized, and it is no
        // longer accessed; the length is reset first, so a panicking drop leaks the other items
        unsafe {
            self.set_len(0);
            ptr::drop_in_place(ptr::slice_from_raw_parts_mut(self.get(0), len));
            dealloc(self.header.as_ptr().cast(), Self::layout(capacity).0);
        }
    }
}

// TODO
/// An atomic [`ThinVec`], empty by default, whose items are transferred between threads, with a
/// tag, see [`TAG_MASK`](Self::TAG_MASK).
pub(crate) struct AtomicThinVec<T> {
    ptr: AtomicPtr<ThinVecHeader>,
    _marker: PhantomData<ThinVec<T>>,
}

// SAFETY: the vector only transfers the ownership of its items, as a `Mutex<Vec<T>>`
unsafe impl<T: Send> Send for AtomicThinVec<T> {}
// SAFETY: see above
unsafe impl<T: Send> Sync for AtomicThinVec<T> {}

impl<T> AtomicThinVec<T> {
    // TODO
    /// The bits of the tag, stored in the alignment of the pointer (at least one bit).
    pub(crate) const TAG_MASK: usize = align_of::<ThinVecHeader>() - 1;

    #[cfg_attr(loom, const_fn::const_fn(cfg(false)))]
    pub(crate) const fn new() -> Self {
        Self {
            ptr: AtomicPtr::new(NULL.cast()),
            _marker: PhantomData,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ptr.load(Relaxed).is_null()
    }

    // TODO
    /// Takes the stored vector and its tag, leaving an empty one, with a null tag.
    pub(crate) fn take(&self) -> (ThinVec<T>, usize) {
        let ptr = self.ptr.swap(NULL.cast(), Acquire);
        let tag = ptr.addr() & Self::TAG_MASK;
        // TODO
        // The stored vector is owned once taken
        let vec =
            NonNull::new(ptr.without_flag(Self::TAG_MASK)).map_or_else(ThinVec::new, |header| {
                ThinVec {
                    header,
                    _marker: PhantomData,
                }
            });
        (vec, tag)
    }

    // TODO
    /// Merges the vector into the stored one, ORing their tags; the tag of an empty vector is
    /// dropped with it.
    pub(crate) fn merge(&self, vec: ThinVec<T>, mut tag: usize) {
        debug_assert_eq!(tag & !Self::TAG_MASK, 0);
        // TODO
        // Not dropped once stored, as then owned by the `AtomicThinVec`
        if !vec.is_empty() {
            let mut vec = ManuallyDrop::new(vec);
            while (self.ptr)
                .compare_exchange(
                    NULL.cast(),
                    vec.header.as_ptr().with_flag(tag),
                    Release,
                    Relaxed,
                )
                .is_err()
            {
                let (other, other_tag) = self.take();
                vec.merge(other);
                tag |= other_tag;
            }
        }
    }
}

impl<T> Drop for AtomicThinVec<T> {
    fn drop(&mut self) {
        drop(self.take());
    }
}

impl<T> fmt::Debug for AtomicThinVec<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicThinVec").finish_non_exhaustive()
    }
}

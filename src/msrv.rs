// 1.82: `addr_of` --> `&raw const`

use crate::loom::sync::atomic::{AtomicPtr, Ordering};

// TODO
// Unstable: `Option<NonNull<T>>::or_null` (accepted, not implemented yet)
#[allow(dead_code)]
pub(crate) trait OptionNonNullExt<T> {
    fn or_null(self) -> *mut T;
}

impl<T> OptionNonNullExt<T> for Option<ptr::NonNull<T>> {
    #[inline(always)]
    fn or_null(self) -> *mut T {
        match self {
            Some(ptr) => ptr.as_ptr(),
            None => ptr::null_mut(),
        }
    }
}

// 1.76: `Result::inspect`
#[allow(dead_code)]
pub(crate) trait ResultExt<T, E>: Sized {
    fn inspect<F: FnOnce(&T)>(self, f: F) -> Self;
}

impl<T, E> ResultExt<T, E> for Result<T, E> {
    fn inspect<F: FnOnce(&T)>(self, f: F) -> Self {
        if let Ok(ref t) = self {
            f(t);
        }
        self
    }
}

#[allow(dead_code)]
pub(crate) trait StrictProvenance<T>: Sized + Copy {
    type Addr;
    fn addr(self) -> Self::Addr;
    fn with_addr(self, addr: Self::Addr) -> Self;
    fn map_addr(self, f: impl FnOnce(Self::Addr) -> Self::Addr) -> Self {
        self.with_addr(f(self.addr()))
    }
}

impl<T> StrictProvenance<T> for *const T {
    type Addr = usize;
    fn addr(self) -> Self::Addr {
        self as usize
    }
    fn with_addr(self, addr: Self::Addr) -> Self {
        let ptr_addr = self as isize;
        let dest_addr = addr as isize;
        let offset = dest_addr.wrapping_sub(ptr_addr);
        self.cast::<u8>().wrapping_offset(offset).cast()
    }
}

impl<T> StrictProvenance<T> for *mut T {
    type Addr = usize;
    fn addr(self) -> Self::Addr {
        self as usize
    }
    fn with_addr(self, addr: Self::Addr) -> Self {
        self.cast_const().with_addr(addr).cast_mut()
    }
}

// 1.84: `NonNull::addr`/`NonNull::with_addr`
impl<T> StrictProvenance<T> for ptr::NonNull<T> {
    type Addr = core::num::NonZeroUsize;
    fn addr(self) -> Self::Addr {
        // SAFETY: the pointer is not null
        unsafe { core::num::NonZeroUsize::new_unchecked(self.as_ptr().addr()) }
    }
    fn with_addr(self, addr: Self::Addr) -> Self {
        // SAFETY: the address is not zero
        unsafe { ptr::NonNull::new_unchecked(self.as_ptr().with_addr(addr.get())) }
    }
}

// 1.87: `offset_from_unsigned`
#[allow(dead_code)]
pub(crate) trait OffsetFromUnsigned<T> {
    unsafe fn offset_from_unsigned(self, origin: *const T) -> usize;
}

impl<T> OffsetFromUnsigned<T> for *const T {
    #[inline(always)]
    unsafe fn offset_from_unsigned(self, origin: *const T) -> usize {
        // SAFETY: same function contract
        let offset = unsafe { self.offset_from(origin) };
        unsafe { hint::assert_unchecked(offset >= 0) };
        offset as usize
    }
}

// TODO
// 1.80: `NonNull::add`/`NonNull::write`, 1.87: `NonNull::offset_from_unsigned`; shadowed by the
// inherent methods when available
#[allow(dead_code)]
pub(crate) trait NonNullExt<T> {
    unsafe fn add(self, count: usize) -> Self;
    unsafe fn write(self, val: T);
    unsafe fn offset_from_unsigned(self, origin: ptr::NonNull<T>) -> usize;
}

impl<T> NonNullExt<T> for ptr::NonNull<T> {
    #[inline(always)]
    unsafe fn add(self, count: usize) -> Self {
        // SAFETY: same function contract, the result is in bounds of the allocation, so non-null
        unsafe { ptr::NonNull::new_unchecked(self.as_ptr().add(count)) }
    }
    #[inline(always)]
    unsafe fn write(self, val: T) {
        // SAFETY: same function contract
        unsafe { self.as_ptr().write(val) }
    }
    #[inline(always)]
    unsafe fn offset_from_unsigned(self, origin: ptr::NonNull<T>) -> usize {
        // SAFETY: same function contract
        unsafe { (self.as_ptr().cast_const()).offset_from_unsigned(origin.as_ptr()) }
    }
}

// TODO
// 1.99: `Box::into_non_null`/`Box::from_non_null`
#[allow(dead_code)]
pub(crate) trait BoxExt<T> {
    fn into_non_null(b: Self) -> ptr::NonNull<T>;
    unsafe fn from_non_null(ptr: ptr::NonNull<T>) -> Self;
}

impl<T> BoxExt<T> for alloc::boxed::Box<T> {
    fn into_non_null(b: Self) -> ptr::NonNull<T> {
        unsafe { ptr::NonNull::new_unchecked(Self::into_raw(b)) }
    }
    unsafe fn from_non_null(ptr: ptr::NonNull<T>) -> Self {
        unsafe { Self::from_raw(ptr.as_ptr()) }
    }
}

// TODO
// 1.95: `AtomicPtr::update`, 1.91: `AtomicPtr::fetch_or`; shadowed by the inherent methods when
// available (loom has `update`, not `fetch_or`)
#[allow(dead_code)]
pub(crate) trait AtomicPtrExt<T> {
    fn update(
        &self,
        set_order: Ordering,
        fetch_order: Ordering,
        f: impl FnMut(*mut T) -> *mut T,
    ) -> *mut T;
    fn fetch_or(&self, val: usize, order: Ordering) -> *mut T {
        let fetch_order = match order {
            Ordering::Relaxed | Ordering::Release => Ordering::Relaxed,
            Ordering::Acquire | Ordering::AcqRel => Ordering::Acquire,
            _ => Ordering::SeqCst,
        };
        self.update(order, fetch_order, |ptr| ptr.map_addr(|addr| addr | val))
    }
}

impl<T> AtomicPtrExt<T> for AtomicPtr<T> {
    #[cfg(not(loom))]
    fn update(
        &self,
        set_order: Ordering,
        fetch_order: Ordering,
        mut f: impl FnMut(*mut T) -> *mut T,
    ) -> *mut T {
        let mut prev = self.load(fetch_order);
        loop {
            match self.compare_exchange_weak(prev, f(prev), set_order, fetch_order) {
                Ok(prev) => return prev,
                Err(next) => prev = next,
            }
        }
    }
    #[cfg(loom)]
    fn update(
        &self,
        set_order: Ordering,
        fetch_order: Ordering,
        f: impl FnMut(*mut T) -> *mut T,
    ) -> *mut T {
        AtomicPtr::update(self, set_order, fetch_order, f)
    }
}

// TODO
// 1.87: `Vec::extract_if`, for the full range only, and eager (the filter is applied at the call,
// the extracted elements are returned in a new `Vec`); shadowed by the inherent method when
// available
#[allow(dead_code)]
pub(crate) trait VecExt<T> {
    fn extract_if<F: FnMut(&mut T) -> bool>(
        &mut self,
        range: core::ops::RangeFull,
        filter: F,
    ) -> alloc::vec::IntoIter<T>;
}

impl<T> VecExt<T> for alloc::vec::Vec<T> {
    fn extract_if<F: FnMut(&mut T) -> bool>(
        &mut self,
        _: core::ops::RangeFull,
        mut filter: F,
    ) -> alloc::vec::IntoIter<T> {
        let mut extracted = alloc::vec::Vec::new();
        let mut index = 0;
        while index < self.len() {
            if filter(&mut self[index]) {
                extracted.push(self.remove(index));
            } else {
                index += 1;
            }
        }
        extracted.into_iter()
    }
}

pub(crate) mod prelude {
    // TODO
    // 1.80: `size_of`/`align_of` in the prelude
    pub(crate) use core::mem::{align_of, size_of};
}

pub(crate) mod fmt {
    pub(crate) use core::fmt::*;

    // 1.93: `fmt::from_fn`
    pub(crate) fn from_fn<F: Fn(&mut Formatter<'_>) -> Result>(f: F) -> FromFn<F> {
        FromFn(f)
    }

    pub(crate) struct FromFn<F>(F);

    impl<F: Fn(&mut Formatter<'_>) -> Result> Debug for FromFn<F> {
        fn fmt(&self, f: &mut Formatter<'_>) -> Result {
            (self.0)(f)
        }
    }
}

pub(crate) mod mem {
    pub(crate) use core::mem::*;
    use core::{
        fmt,
        ops::{Deref, DerefMut},
    };

    // TODO
    // 1.100: `mem::DropGuard`
    /// Wraps a value, passed to a function when the guard is dropped, including on unwinding.
    pub(crate) struct DropGuard<T, F: FnOnce(T)> {
        inner: ManuallyDrop<T>,
        f: ManuallyDrop<F>,
    }

    #[allow(dead_code)]
    impl<T, F: FnOnce(T)> DropGuard<T, F> {
        pub(crate) const fn new(inner: T, f: F) -> Self {
            Self {
                inner: ManuallyDrop::new(inner),
                f: ManuallyDrop::new(f),
            }
        }

        pub(crate) fn dismiss(guard: Self) -> T {
            let mut guard = ManuallyDrop::new(guard);
            // SAFETY: the guard is not dropped, so its fields are taken once
            unsafe {
                drop(ManuallyDrop::take(&mut guard.f));
                ManuallyDrop::take(&mut guard.inner)
            }
        }
    }

    impl<T, F: FnOnce(T)> Deref for DropGuard<T, F> {
        type Target = T;
        fn deref(&self) -> &T {
            &self.inner
        }
    }

    impl<T, F: FnOnce(T)> DerefMut for DropGuard<T, F> {
        fn deref_mut(&mut self) -> &mut T {
            &mut self.inner
        }
    }

    impl<T, F: FnOnce(T)> Drop for DropGuard<T, F> {
        fn drop(&mut self) {
            // SAFETY: the fields are only taken here
            unsafe { ManuallyDrop::take(&mut self.f)(ManuallyDrop::take(&mut self.inner)) };
        }
    }

    impl<T: fmt::Debug, F: FnOnce(T)> fmt::Debug for DropGuard<T, F> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            fmt::Debug::fmt(&**self, f)
        }
    }
}

pub(crate) mod hint {
    pub(crate) use core::hint::*;

    // 1.81: `hint::assert_unchecked`
    #[inline(always)]
    pub(crate) const unsafe fn assert_unchecked(cond: bool) {
        if !cond {
            unsafe { unreachable_unchecked() }
        }
    }

    // 1.95: `hint::cold_path`
    #[cold]
    #[inline(always)]
    pub(crate) const fn cold_path() {}
}

pub(crate) mod ptr {
    pub(crate) use core::ptr::*;

    pub(crate) const fn from_ref<T: ?Sized>(t: &T) -> *const T {
        t as _
    }

    pub(crate) const fn without_provenance_mut<T>(addr: usize) -> *mut T {
        null_mut::<u8>().wrapping_add(addr).cast()
    }
}

#[cfg(any(
    feature = "membarrier",
    feature = "default-thread-executor",
    feature = "default-tokio-executor"
))]
#[allow(dead_code)] // `membarrier` only uses it on some platforms
pub(crate) mod sync {
    use core::{cell::UnsafeCell, mem::MaybeUninit};
    use std::sync::Once;

    // 1.70: `sync::OnceLock`
    pub(crate) struct OnceLock<T> {
        once: Once,
        value: UnsafeCell<MaybeUninit<T>>,
    }

    // SAFETY: the value is written once, under `once`, and only shared after it
    unsafe impl<T: Send + Sync> Sync for OnceLock<T> {}
    // SAFETY: the value is owned
    unsafe impl<T: Send> Send for OnceLock<T> {}

    impl<T> OnceLock<T> {
        pub(crate) const fn new() -> Self {
            Self {
                once: Once::new(),
                value: UnsafeCell::new(MaybeUninit::uninit()),
            }
        }

        pub(crate) fn get(&self) -> Option<&T> {
            if !self.once.is_completed() {
                return None;
            }
            // SAFETY: written before the completion of `once`, which synchronizes with it
            Some(unsafe { (*self.value.get()).assume_init_ref() })
        }

        pub(crate) fn get_or_init(&self, f: impl FnOnce() -> T) -> &T {
            // TODO
            // `call_once_force`, so that a panicking `f` doesn't poison it, as `OnceLock`
            self.once.call_once_force(|_| {
                // SAFETY: the single writer, under `once`
                unsafe { (*self.value.get()).write(f()) };
            });
            // SAFETY: written before the completion of `once`
            unsafe { (*self.value.get()).assume_init_ref() }
        }
    }

    impl<T> Drop for OnceLock<T> {
        fn drop(&mut self) {
            if self.once.is_completed() {
                // SAFETY: written before the completion of `once`
                unsafe { self.value.get_mut().assume_init_drop() };
            }
        }
    }
}

// TODO
//! Storage of the thread-local node of a domain in a POSIX pthread key, see [`PthreadKey`].

use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    mem::MaybeUninit,
    ptr::{self, NonNull},
    sync::atomic::{
        AtomicBool,
        Ordering::{Acquire, Relaxed, Release},
    },
};

use crossbeam_utils::CachePadded;

use crate::{
    domain::{Domain, DomainNode, DomainNodeStorage},
    utils::defer,
};

// TODO
/// A pthread key holding the pointer of the thread-local node of a domain.
///
/// It is created at its first use, returning a [`PthreadKeyCreated`], the [`DomainNodeStorage`]
/// of the domain.
#[derive(Debug)]
pub struct PthreadKey<D> {
    created: AtomicBool,
    mutex: UnsafeCell<libc::pthread_mutex_t>,
    key: UnsafeCell<MaybeUninit<libc::pthread_key_t>>,
    _padding: CachePadded<()>,
    _domain: PhantomData<D>,
}

// SAFETY: the key is only written by its creation, under the mutex, and read after it
unsafe impl<D> Sync for PthreadKey<D> {}

impl<D> PthreadKey<D> {
    // TODO
    /// Creates a pthread key, not created yet in the pthread sense, see [`create`](Self::create).
    pub const fn new() -> Self {
        Self {
            created: AtomicBool::new(false),
            mutex: UnsafeCell::new(libc::PTHREAD_MUTEX_INITIALIZER),
            key: UnsafeCell::new(MaybeUninit::uninit()),
            _padding: CachePadded::new(()),
            _domain: PhantomData,
        }
    }

    // TODO
    /// # Safety
    ///
    /// The key must have been created.
    #[inline(always)]
    unsafe fn get(&self) -> libc::pthread_key_t {
        // SAFETY: the key is created, so initialized, and no longer written
        unsafe { (*self.key.get()).assume_init() }
    }
}

impl<D: Domain> PthreadKey<D> {
    // TODO
    /// Creates the key if not already done, with a destructor releasing the thread-local node at
    /// the thread's exit.
    ///
    /// # Panics
    ///
    /// Panics if `pthread_key_create` fails, e.g. if the maximal number of keys is reached.
    #[inline(always)]
    pub fn create(&'static self) -> PthreadKeyCreated<D> {
        if !self.created.load(Acquire) {
            self.create_slow();
        }
        PthreadKeyCreated(self)
    }

    #[cold]
    fn create_slow(&'static self) {
        unsafe extern "C" fn release_node<D: Domain>(ptr: *mut libc::c_void) {
            if let Some(ptr) = NonNull::new(ptr) {
                // SAFETY: the pointer of a node given to the storage's `set`
                drop(unsafe { DomainNode::<D>::from_non_null(ptr.cast()) });
            }
        }
        // SAFETY: the mutex is initialized, and never moved, as `self` is `'static`
        unsafe { libc::pthread_mutex_lock(self.mutex.get()) };
        let _unlock = defer(|| {
            // SAFETY: locked above
            unsafe { libc::pthread_mutex_unlock(self.mutex.get()) };
        });
        // TODO
        // Relaxed, as the creation, if any, is synchronized by the mutex
        if self.created.load(Relaxed) {
            return;
        }
        // SAFETY: the key is written under the mutex, before `created`
        let res = unsafe {
            libc::pthread_key_create((*self.key.get()).as_mut_ptr(), Some(release_node::<D>))
        };
        assert_eq!(res, 0, "pthread_key_create failed");
        self.created.store(true, Release);
    }

    // TODO
    /// Assumes the key has been created, see [`create`](Self::create).
    ///
    /// # Safety
    ///
    /// The key must have been created.
    #[inline(always)]
    pub unsafe fn assume_created(&'static self) -> PthreadKeyCreated<D> {
        PthreadKeyCreated(self)
    }
}

impl<D> Default for PthreadKey<D> {
    fn default() -> Self {
        Self::new()
    }
}

// TODO
/// A created [`PthreadKey`], the [`DomainNodeStorage`] of its domain.
#[derive(Debug)]
pub struct PthreadKeyCreated<D: Domain>(&'static PthreadKey<D>);

// SAFETY: the pthread key's value is per thread, and only the pointers of the nodes given to
// `replace` are stored in it
unsafe impl<D: Domain> DomainNodeStorage for PthreadKeyCreated<D> {
    type Domain = D;
    #[inline(always)]
    fn get_raw(&self) -> *mut () {
        // SAFETY: the key is created
        unsafe { libc::pthread_getspecific(self.0.get()) }.cast()
    }
    fn replace(&self, node: Option<DomainNode<Self::Domain>>) -> Option<DomainNode<Self::Domain>> {
        let prev = self.get_raw();
        let ptr = node.map_or(ptr::null_mut(), |node| node.into_non_null().as_ptr());
        // SAFETY: the key is created
        unsafe { libc::pthread_setspecific(self.0.get(), ptr.cast()) };
        // SAFETY: the pointer of the node previously given to `replace`
        NonNull::new(prev).map(|prev| unsafe { DomainNode::from_non_null(prev) })
    }
}

#[cfg(all(test, feature = "std", not(loom)))]
mod tests {
    use std::{cell::Cell, sync::Barrier, thread};

    use super::PthreadKey;
    use crate::domain::{test_domain, DomainExt, DomainNodeStorage};

    #[test]
    fn pthread_key() {
        test_domain!(TestDomain);
        static KEY: PthreadKey<TestDomain> = PthreadKey::new();
        let barrier = Barrier::new(2);
        let acquire_and_store = || {
            // Created concurrently by both threads
            let key = KEY.create();
            assert!(key.get_raw().is_null());
            assert!(key.replace(Some(TestDomain::acquire_node())).is_none());
            let node_ptr = key.get_raw();
            assert!(!node_ptr.is_null());
            // Both threads hold their node
            barrier.wait();
            assert_eq!(key.get_raw(), node_ptr);
            let node = key.replace(None).unwrap();
            assert!(key.get_raw().is_null());
            assert!(key.replace(Some(node)).is_none());
            assert_eq!(key.get_raw(), node_ptr);
            // Released by the key's destructor at the thread's exit
            node_ptr as usize
        };
        let mut node_ptrs = thread::scope(|s| {
            [s.spawn(acquire_and_store), s.spawn(acquire_and_store)].map(|t| t.join().unwrap())
        });
        let mut expected = [TestDomain::acquire_node(), TestDomain::acquire_node()]
            .map(|node| Cell::new(Some(node)).get_raw() as usize);
        node_ptrs.sort();
        expected.sort();
        assert_eq!(node_ptrs, expected);
    }
}

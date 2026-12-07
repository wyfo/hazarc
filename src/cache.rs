//! Cache wrapper to optimize atomic loads of Arc-like pointers.

use crate::{
    arc::NonNullArcPtr,
    atomic::{AtomicRef, CachedOrReloaded},
};

/// A cache for a shared [`Atomic`](crate::atomic::Atomic).
///
/// Built as a wrapper around [`Atomic::load_cached`](crate::atomic::Atomic::load_cached),
/// it essentially makes loads of up-to-date Arcs free, but requires a mutable reference.
///
/// As the cache stores the latest loaded Arc, it can delay its reclamation until a new Arc
/// is loaded.
///
/// # Examples
///
/// ```rust
/// # use std::sync::Arc;
/// # use hazarc::Atomic;
/// let atomic = Arc::new(Atomic::<Arc<usize>>::from(0));
/// let mut cache = hazarc::Cache::new(atomic);
/// assert_eq!(**cache.load(), 0);
/// ```
///
/// It also works with `Option`.
///
/// ```rust
/// # use std::sync::Arc;
/// # use hazarc::Atomic;
/// let atomic = Arc::new(Atomic::<Option<Arc<usize>>>::none());
/// let mut cache = hazarc::Cache::new(atomic);
/// assert_eq!(cache.load_opt(), None);
/// ```
#[derive(Debug, Clone)]
pub struct Cache<A: AtomicRef> {
    inner: A,
    cached: A::Arc,
}

impl<A: AtomicRef> Cache<A> {
    /// Constructs a new `Cache`, loading and storing the up-to-date Arc.
    #[inline]
    pub fn new(inner: A) -> Self {
        let cached = inner.atomic().load_owned();
        Self { inner, cached }
    }

    /// Accesses the inner shared `Atomic`.
    pub fn inner(&self) -> &A {
        &self.inner
    }

    /// Consumes the cache to returns the inner shared `Atomic`.
    pub fn into_inner(self) -> A {
        self.inner
    }

    /// Returns a reference the cached Arc, updating it when it is outdated.
    #[inline]
    pub fn load(&mut self) -> &A::Arc {
        self.inner.atomic().load_cached(&mut self.cached)
    }

    /// Returns a reference to the cached Arc if it is up-to-date, or loads the latest Arc.
    ///
    /// Contrary to [`load`](Self::load), it doesn't require a mutable reference; as a consequence,
    /// the cached Arc is not updated when the latest Arc is loaded.
    ///
    /// This method is intended for workflows where the atomic Arc is unlikely to be updated after
    /// the cache construction.
    #[inline]
    pub fn load_shared(&self) -> CachedOrReloaded<'_, A::Arc, A::Domain> {
        self.inner.atomic().load_cached_or_reload(&self.cached)
    }
}

impl<A: AtomicRef<Arc = Option<B>>, B: NonNullArcPtr> Cache<A> {
    /// Returns a reference the cached Arc, updating it when it is outdated, as an `Option`.
    ///
    /// See [`load`](Self::load).
    #[inline]
    pub fn load_opt(&mut self) -> Option<&B> {
        self.load().as_ref()
    }
}

impl<A: AtomicRef> From<A> for Cache<A> {
    fn from(value: A) -> Self {
        Self::new(value)
    }
}

#[cfg(all(test, feature = "std", not(loom)))]
mod tests {
    use alloc::sync::Arc;

    use crate::{domain::test_domain, Atomic, Cache};

    #[test]
    fn cache() {
        test_domain!(TestDomain);
        let atomic = Arc::new(Atomic::<Arc<usize>, TestDomain>::from(0));
        let mut cache = Cache::new(atomic);
        assert_eq!(**cache.load(), 0);
        cache.inner().store(1.into());
        assert_eq!(**cache.load(), 1);
        assert_eq!(*cache.cached, 1);
    }

    #[test]
    fn cache_option() {
        test_domain!(TestDomain);
        let atomic = Arc::new(Atomic::<Option<Arc<usize>>, TestDomain>::from(0));
        let mut cache = Cache::new(atomic);
        assert_eq!(**cache.load_opt().unwrap(), 0);
        cache.inner().store(None);
        assert!(cache.load_opt().is_none());
        assert_eq!(cache.cached, None);
    }
}

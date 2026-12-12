// TODO
//! Default reclamation of the retired Arcs, in the retiring thread, or by an executor.

use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    mem::MaybeUninit,
    sync::atomic::{
        AtomicBool, AtomicUsize,
        Ordering::{AcqRel, Acquire, Relaxed, Release},
        fence,
    },
};

use crate::{
    domain::{DeferredReclamation, DelegatedReclamation, Domain, DomainExt},
    reclamation::ReclamationResult,
    utils::{ErasedFn, defer},
};

// TODO
/// Default threshold of retired Arcs triggering a reclamation, see
/// [`ThresholdReclamation::set_threshold`].
const DEFAULT_THRESHOLD: usize = 32;

// TODO
// States of the in-thread reclamation of a thread, in its node, see
// `ThresholdReclamation::try_reclaim`.
pub(crate) const IN_THREAD_IDLE: u8 = 0;
const IN_THREAD_RUNNING: u8 = 1;
const IN_THREAD_PENDING: u8 = 2;

// TODO
/// The default [`DeferredReclamation`], reclaiming when the number of Arcs retired since the last
/// reclamation, plus the ones still protected after it, reaches a threshold.
///
/// The threshold is 32 by default, see [`set_threshold`](Self::set_threshold): a low threshold
/// suits the main use case, with few writes, so the memory of the retired Arcs is not kept too
/// long, the minimal period of an executor amortizing the bursts. The still protected Arcs, bounded
/// by the slots, may reach it alone, a reclamation being only requested again if the previous one
/// reclaimed some Arcs.
///
/// The reclamation is in-thread: it is run by the retire reaching the threshold, so the reclaimed
/// Arcs are dropped by any retiring thread; a reclamation requested while the thread is already
/// reclaiming in the domain, e.g. by the drops of the reclaimed Arcs, is run after it.
///
/// The reclamation can be delegated to an executor, e.g. a background thread or an async task, see
/// [`set_executor`](Self::set_executor) and [`executor_reclaim`](Self::executor_reclaim): the task
/// reclaims when the
/// threshold is reached, after a minimal period since the last reclamation, so that a high retire
/// rate doesn't make the reclamations, and their heavy barrier, follow one another, and
/// periodically while some Arcs are retired; it is idle, without timeout, when nothing is
/// retired.
///
/// The reclaimed Arcs may be dropped outside any async runtime context, unless the reclamation
/// is delegated to a task of the runtime, e.g. with `TokioExecutor` (`tokio-executor` feature). If
/// the drop of a value needs one, e.g. to spawn a task with tokio, wrap the value in a
/// [`DropGuard`](core::mem::DropGuard) whose function enters the context, e.g. tokio's
/// `Handle::enter`, before dropping it.
#[derive(Debug)]
pub struct ThresholdReclamation<const MONOTONIC_STATIC_WRITES: bool = true> {
    retire_count: AtomicUsize,
    // TODO
    /// The threshold, see [`Self::set_threshold`].
    reclamation_threshold: AtomicUsize,
    // TODO
    /// Whether an executor has been set, or is being set, by the single `set_executor` winning
    /// its CAS (the ownership of `wake_executor`).
    set_executor_exclusive: AtomicBool,
    // TODO
    /// Whether `wake_executor` is set: written by the owner, before this flag (Release), read
    /// after it (Acquire); cleared by `deallocate`, before the waker is dropped.
    wake_executor_set: AtomicBool,
    // TODO
    /// The waker of the executor, see [`ThresholdReclamation::set_executor`].
    wake_executor: UnsafeCell<MaybeUninit<ErasedFn<bool>>>,
    // TODO
    /// Whether the task is idle, nothing being retired nor protected: the countdown is then lowered
    /// by the threshold (to zero), so the first retire reaches the threshold and wakes the task up.
    /// Only written by the task.
    executor_idle: AtomicBool,
}

// SAFETY: `wake_executor` is written by the single `set_executor` winning the
// `set_executor_exclusive` CAS, only read after the release of `wake_executor_set`, and dropped by
// `deallocate`, which excludes any concurrent use; `ErasedFn` is `Sync`
unsafe impl<const MONOTONIC_STATIC_WRITES: bool> Sync
    for ThresholdReclamation<MONOTONIC_STATIC_WRITES>
{
}

impl<const MONOTONIC_STATIC_WRITES: bool> ThresholdReclamation<MONOTONIC_STATIC_WRITES> {
    // TODO
    /// Sets the threshold of retired Arcs triggering a reclamation (32 by default).
    ///
    /// It is applied from the next reclamation; a threshold of 1 reclaims at every retire.
    ///
    /// # Panics
    ///
    /// Panics if the threshold is not a power of two.
    pub fn set_threshold(&self, threshold: usize) {
        assert!(
            threshold.is_power_of_two(),
            "reclamation threshold must be a power of two"
        );
        (self.reclamation_threshold).store(threshold, Relaxed);
    }

    // TODO
    /// Calls the waker of the executor, if set; otherwise, for [`DefaultDomain`](crate::DefaultDomain)
    /// with the `default-thread-executor` or `default-tokio-executor` feature, wakes its default
    /// executor up, spawned at the first call, see `wake_default_executor`.
    fn wake_executor<D: Domain<Reclamation = Self>>(&self) -> Option<bool> {
        // TODO
        // `D` is unused without the default executor features
        let _ = PhantomData::<D>;
        if !self.wake_executor_set.load(Acquire) {
            #[cfg(any(
                feature = "default-thread-executor",
                feature = "default-tokio-executor"
            ))]
            if D::DEFAULT_DOMAIN {
                return Some(crate::executor::wake_default_executor());
            }
            return None;
        }
        // SAFETY: set before `wake_executor_set`, only dropped by `deallocate`, which excludes any
        // concurrent call; called in place (`F` may have interior mutability)
        Some(unsafe { (*self.wake_executor.get()).assume_init_ref() }.call())
    }

    // TODO
    /// Called by a retire making the countdown, `countdown`, reach zero (threshold reached): resets it
    /// to the threshold, with a single winner, which wakes the executor up if any, or reclaims in
    /// the thread. A winner blocked before waking up only delays the reclamation: the next retires
    /// reach the reset countdown again.
    #[cold]
    #[inline(never)]
    fn try_reclaim<D: Domain<Reclamation = Self>>(&self, count: usize) {
        // TODO
        // The counter can wrap around if a Retired is reclaimed before the counter increment
        if count as isize <= 0 {
            return;
        }
        // TODO
        // The Acquire fence synchronizes with the Release increment of the counter, so the retired
        // Arcs are visible.
        fence(Acquire);
        if let Some(woken) = self.wake_executor::<D>() {
            if woken {
                return;
            }
            #[cfg(feature = "tracing")]
            tracing::warn!("reclamation executor was not woken, reclaiming in the thread");
        }
        // TODO
        // In-thread reclamation, or, if the thread is already reclaiming in the domain (the
        // drops of the reclaimed Arcs may retire and request reclamations), makes it reclaim again
        // after, through the state in the thread's node, as folly's `hazptr_inline_executor_add`
        if D::get_thread_reclamation_state() != IN_THREAD_IDLE {
            D::set_thread_reclamation_state(IN_THREAD_PENDING);
            return;
        }
        let _idle = defer(|| D::set_thread_reclamation_state(IN_THREAD_IDLE));
        loop {
            D::set_thread_reclamation_state(IN_THREAD_RUNNING);
            self.reclaim::<D>();
            if D::get_thread_reclamation_state() != IN_THREAD_PENDING {
                break;
            }
        }
    }

    // TODO
    /// Reclaims the retired Arcs, in a `tracing` span with the `tracing` feature, so the drops of
    /// the reclaimed Arcs are attributed to it, and logs the [`ReclamationResult`].
    ///
    /// The result's `remaining` Arcs are the ones still retired in the domain, see `on_reclaim`.
    fn reclaim<D: Domain<Reclamation = Self>>(&self) -> ReclamationResult {
        #[cfg(feature = "tracing")]
        let _entered = tracing::debug_span!("reclamation").entered();
        let result = D::reclaim();
        #[cfg(feature = "tracing")]
        tracing::debug!(
            reclaimed = result.reclaimed,
            remaining = result.remaining,
            synchronized = result.synchronized,
            "retired Arcs reclaimed"
        );
        result
    }
}

impl<const MONOTONIC_STATIC_WRITES: bool> DelegatedReclamation
    for ThresholdReclamation<MONOTONIC_STATIC_WRITES>
{
    // TODO
    /// Delegates the reclamation to an executor, instead of reclaiming in the thread.
    ///
    /// `wake` must make the executor call [`executor_reclaim`](Self::executor_reclaim) for the
    /// domain, returning `false` if it can't, e.g. if it is stopped: the retire reclaims in the
    /// thread then. It is called by the retire reaching the threshold, i.e. once per threshold of
    /// retires, and by the retires following an idle task; it must not block, e.g. sending to a
    /// bounded channel. It is only dropped by
    /// [`DomainExt::deallocate`](crate::domain::DomainExt::deallocate), after which another
    /// executor can be set; it is boxed only if it doesn't fit in a pointer.
    ///
    /// The executor decides when to call the task: e.g. at least a minimal period after the
    /// previous call, so that the bursts of wakeups don't make the reclamations, and their heavy
    /// barrier, follow one another, and after a maximal period without wakeup while the task is
    /// not idle.
    ///
    /// # Panics
    ///
    /// Panics if an executor has already been set.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use std::{
    ///     sync::mpsc::{self, TrySendError},
    ///     thread,
    ///     time::Duration,
    /// };
    ///
    /// use hazarc::{
    ///     DefaultDomain,
    ///     domain::{DelegatedReclamation, DomainExt},
    /// };
    ///
    /// let (sender, receiver) = mpsc::sync_channel(1);
    /// DefaultDomain::reclamation()
    ///     .set_executor(move || sender.try_send(()) != Err(TrySendError::Disconnected(())));
    /// thread::spawn(move || {
    ///     loop {
    ///         let result = DefaultDomain::reclamation().executor_reclaim::<DefaultDomain>();
    ///         let _ = if result.remaining > 0 {
    ///             receiver.recv_timeout(Duration::from_secs(2)).ok()
    ///         } else {
    ///             receiver.recv().ok()
    ///         };
    ///         thread::sleep(Duration::from_millis(10)); // minimal period
    ///     }
    /// });
    /// ```
    ///
    /// See also the executors provided with the `thread-executor` and `tokio-executor` features,
    /// `ThreadExecutor` and `TokioExecutor`.
    /// The `default-thread-executor` and `default-tokio-executor` features call it for
    /// `DefaultDomain`, with one of these executors.
    fn set_executor(&self, wake: impl Fn() -> bool + Send + Sync + 'static) {
        if (self.set_executor_exclusive)
            .compare_exchange(false, true, Relaxed, Relaxed)
            .is_err()
        {
            panic!("reclamation executor already set");
        }
        // SAFETY: the single writer, before `wake_executor_set`, see `ThresholdReclamation`
        unsafe { (*self.wake_executor.get()).write(ErasedFn::new(wake)) };
        self.wake_executor_set.store(true, Release);
    }

    // TODO
    /// Reclaims the retired Arcs of the domain `D`, called by the executor when woken up by the
    /// retires, see [`set_executor`](Self::set_executor), or periodically; returns the
    /// [`ReclamationResult`], whose [`remaining`](ReclamationResult::remaining) Arcs still retired
    /// in the domain mean that it must be called again after a period (e.g. a maximal one) without
    /// wakeup, none meaning idle.
    ///
    /// It reclaims the retired Arcs. A reclamation finding nothing makes the task idle: the next
    /// retire wakes the executor up, and the task then only returns the remaining Arcs, without
    /// reclaiming, as
    /// if a reclamation had just happened. If the still protected Arcs reach the threshold, it wakes
    /// the executor up again.
    fn executor_reclaim<D: Domain<Reclamation = Self>>(&self) -> ReclamationResult {
        // TODO
        // Acquire to not miss any Retired counted
        let count_before = self.retire_count.load(Acquire);
        // TODO
        // The counter can wrap around if a Retired is reclaimed before the counter increment
        let count_before = (count_before as isize).max(0) as usize;
        if count_before == 0 {
            self.executor_idle.store(true, Relaxed);
            return ReclamationResult::default();
        }
        let was_idle = self.executor_idle.load(Relaxed) && self.executor_idle.swap(false, Relaxed);
        let threshold = self.reclamation_threshold.load(Relaxed);
        if was_idle && count_before < threshold {
            return ReclamationResult {
                remaining: count_before,
                ..Default::default()
            };
        }
        // TODO
        // `remaining` is the count after the reclamation, see `on_reclaim`
        let result = self.reclaim::<D>();
        if result.remaining >= threshold && result.reclaimed > 0 {
            self.wake_executor::<D>();
        } else if result.remaining == 0 {
            self.executor_idle.store(true, Relaxed);
        }
        result
    }
}

impl<const MONOTONIC_STATIC_WRITES: bool> DeferredReclamation
    for ThresholdReclamation<MONOTONIC_STATIC_WRITES>
{
    const NEW: Self = Self {
        retire_count: AtomicUsize::new(0),
        reclamation_threshold: AtomicUsize::new(DEFAULT_THRESHOLD),
        set_executor_exclusive: AtomicBool::new(false),
        wake_executor_set: AtomicBool::new(false),
        wake_executor: UnsafeCell::new(MaybeUninit::uninit()),
        executor_idle: AtomicBool::new(false),
    };
    const MONOTONIC_STATIC_WRITES: bool = MONOTONIC_STATIC_WRITES;

    // TODO
    /// The state of the in-thread reclamation of the node's owner, see `IN_THREAD_IDLE`.
    type NodeState = u8;

    fn on_retire<D: Domain<Reclamation = Self>>(&self) {
        // TODO
        // Release so the retired Arcs are visible to the reclamation
        let count = self.retire_count.fetch_add(1, Release) + 1;
        let threshold = self.reclamation_threshold.load(Relaxed);
        if count & (threshold - 1) == 0 {
            self.try_reclaim::<D>(count);
        // TODO
        // Wake idle executor
        } else if count == 1 {
            self.wake_executor::<D>();
        }
    }

    // TODO
    // `remaining` reports the Arcs still retired in the domain, counted or not by this
    // reclamation; Acquire to not miss any Retired counted
    fn on_reclaim<D: Domain<Reclamation = Self>>(&self, result: &mut ReclamationResult) {
        let count = if result.reclaimed > 0 {
            self.retire_count
                .fetch_sub(result.reclaimed, AcqRel)
                .wrapping_sub(result.reclaimed)
        } else {
            self.retire_count.load(Acquire)
        };
        // TODO
        // The counter can wrap around if a Retired is reclaimed before the counter increment
        result.remaining = (count as isize).max(0) as usize;
    }

    // TODO
    // A manual reclamation, bypassing the countdown, only gives harmless false positives
    fn has_retired<D: Domain<Reclamation = Self>>(&self) -> Option<bool> {
        // TODO
        // The counter can wrap around if a Retired is reclaimed before the counter increment
        Some(self.retire_count.load(Relaxed) as isize > 0)
    }

    // TODO
    /// Drops the waker of the executor, if set, so that another one can be set, and resets the
    /// counter; the threshold is kept.
    unsafe fn deallocate(&self) {
        if self.wake_executor_set.load(Relaxed) {
            self.wake_executor_set.store(false, Relaxed);
            // SAFETY: set before `wake_executor_set`; not called anymore, as no reclamation is
            // ongoing nor started during the call (contract of `DomainExt::deallocate`)
            unsafe { (*self.wake_executor.get()).assume_init_drop() };
        }
        self.set_executor_exclusive.store(false, Relaxed);
        self.retire_count.store(0, Relaxed);
        self.executor_idle.store(false, Relaxed);
    }
}

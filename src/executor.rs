// TODO
//! Executors of a [`DelegatedReclamation`], e.g. [`ThresholdReclamation`], see
//! [`DelegatedReclamation::set_executor`].

#[cfg(any(feature = "thread-executor", feature = "tokio-executor"))]
use core::marker::PhantomData;
use core::{
    future::Future,
    ops::{Add, Sub},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    time::Duration,
};
#[cfg(any(feature = "thread-executor", feature = "tokio-executor"))]
use std::sync::Arc;
#[cfg(feature = "thread-executor")]
use std::{
    sync::mpsc,
    sync::mpsc::{SyncSender, TrySendError},
    thread,
    thread::JoinHandle,
};

#[cfg(any(feature = "thread-executor", feature = "tokio-executor"))]
use crate::domain::DomainExt;
#[allow(unused_imports)]
use crate::domain::ThresholdReclamation;
use crate::{
    domain::{DeferredReclamation, Domain, ReclamationResult},
    utils::FutureExt,
};

// TODO
/// A [`DeferredReclamation`] which can be delegated to an executor, e.g. a background thread or an
/// async task, see [`ThresholdReclamation`], and the executors provided with the `thread-executor`
/// and `tokio-executor` features, `ThreadExecutor` and `TokioExecutor`.
pub trait DelegatedReclamation: DeferredReclamation {
    // TODO
    /// Delegates the reclamation to an executor, instead of the default one, e.g. in the retiring
    /// thread.
    ///
    /// `wake` must make the executor call [`executor_reclaim`](Self::executor_reclaim), returning
    /// `false` if it can't, e.g. if it is stopped.
    fn set_executor(&self, wake: impl Fn() -> bool + Send + Sync + 'static);
    // TODO
    /// Reclaims the retired Arcs of the domain `D`, called by the executor when woken up, see
    /// [`set_executor`](Self::set_executor), or after a period without wakeup if some Arcs are
    /// [`remaining`](ReclamationResult::remaining).
    fn executor_reclaim<D: Domain<Reclamation = Self>>(&self) -> ReclamationResult;
}

// TODO
/// The loop of an executor of [`DelegatedReclamation::executor_reclaim`], independent of the way
/// it waits for the wakeups, and of its clock (`no_std`), see [`run_async`](Self::run_async) and
/// [`run_sync`](Self::run_sync).
///
/// The task is called each time the executor is woken up, or after the maximal period if the task
/// is not idle, but not before the minimal period since the previous call; once stopped, the loop
/// reclaims until a reclamation reclaims nothing.
#[derive(Debug)]
pub struct ReclamationLoop {
    min_period: AtomicUsize,
    max_period: AtomicUsize,
    stopped: AtomicBool,
}

impl ReclamationLoop {
    // TODO
    /// Creates an executor with the given periods, see [`set_min_period`](Self::set_min_period)
    /// and [`set_max_period`](Self::set_max_period).
    ///
    /// # Panics
    ///
    /// Panics if a period exceeds `usize::MAX` microseconds, or if the maximal period is below 1
    /// microsecond.
    pub const fn new(min_period: Duration, max_period: Duration) -> Self {
        Self {
            min_period: AtomicUsize::new(Self::check_period(min_period, false)),
            max_period: AtomicUsize::new(Self::check_period(max_period, true)),
            stopped: AtomicBool::new(false),
        }
    }

    const fn check_period(period: Duration, is_max_period: bool) -> usize {
        let micros = period.as_micros();
        if is_max_period && micros == 0 {
            panic!("max_period must be at least 1 microsecond");
        } else if micros > usize::MAX as u128 {
            panic!("period cannot exceed usize::MAX microseconds");
        }
        micros as usize
    }

    // TODO
    /// Sets the minimal period since the previous call of the reclamation task, even when woken
    /// up, so that the bursts of wakeups don't make the reclamations, and their heavy barrier,
    /// follow one another; applied from the next call.
    ///
    /// # Panics
    ///
    /// Panics if the period exceeds `usize::MAX` microseconds.
    pub fn set_min_period(&self, min_period: Duration) {
        self.min_period
            .store(Self::check_period(min_period, false), Relaxed);
    }

    // TODO
    /// Sets the period after which the reclamation task is called without wakeup, while it is not
    /// idle, i.e. while some Arcs are retired below the threshold or still protected; applied from
    /// the next call.
    ///
    /// # Panics
    ///
    /// Panics if the period exceeds `usize::MAX` microseconds, or is below 1 microsecond.
    pub fn set_max_period(&self, max_period: Duration) {
        self.max_period
            .store(Self::check_period(max_period, true), Relaxed);
    }

    fn period(atomic_period: &AtomicUsize) -> impl FnMut() -> Duration + '_ {
        let mut period_us = 0;
        let mut period = Duration::ZERO;
        move || {
            let loaded = atomic_period.load(Relaxed);
            if loaded != period_us {
                period_us = loaded;
                period = Duration::from_micros(period_us as _);
            }
            period
        }
    }

    async fn run<
        R: Fn() -> ReclamationResult,
        W: Fn(Option<Duration>) -> Fut,
        Fut: Future,
        C: Fn() -> I,
        I: Copy + Ord + Add<Duration, Output = I> + Sub<Duration, Output = I> + Sub<Output = Duration>,
    >(
        &self,
        reclaim: R,
        wait: W,
        clock: C,
    ) {
        let mut min_period = Self::period(&self.min_period);
        let mut max_period = Self::period(&self.max_period);
        let mut last_reclamation = clock();
        while !self.stopped.load(Relaxed) {
            let next_reclamation = last_reclamation + min_period();
            let now = clock();
            let timeout = if now >= next_reclamation {
                last_reclamation = now;
                (reclaim().remaining > 0).then(&mut max_period)
            } else {
                Some(next_reclamation - now)
            };
            wait(timeout).await;
        }
        reclaim(); // handle idle
        while reclaim().reclaimed > 0 {}
    }

    // TODO
    /// Runs the loop until [`stop`](Self::stop), calling `reclaim`, i.e.
    /// [`DelegatedReclamation::executor_reclaim`], and waiting for a wakeup with `wait`, with a
    /// timeout if any, `clock` giving the current instant.
    pub async fn run_async<
        R: Fn() -> ReclamationResult,
        W: Fn(Option<Duration>) -> Fut,
        Fut: Future,
        C: Fn() -> I,
        I: Copy + Ord + Add<Duration, Output = I> + Sub<Duration, Output = I> + Sub<Output = Duration>,
    >(
        &self,
        reclaim: R,
        wait: W,
        clock: C,
    ) {
        let run = self.run(reclaim, wait, clock);
        #[cfg(feature = "tracing")]
        let run =
            tracing::Instrument::instrument(run, tracing::debug_span!("reclamation_executor"));
        run.await;
    }

    // TODO
    /// Runs the loop with a blocking `wait`, see [`run_async`](Self::run_async).
    pub fn run_sync<
        R: Fn() -> ReclamationResult,
        W: Fn(Option<Duration>),
        C: Fn() -> I,
        I: Copy + Ord + Add<Duration, Output = I> + Sub<Duration, Output = I> + Sub<Output = Duration>,
    >(
        &self,
        reclaim: R,
        wait: W,
        clock: C,
    ) {
        #[allow(clippy::unit_arg)]
        self.run_async(reclaim, |timeout| core::future::ready(wait(timeout)), clock)
            .now_or_never()
            .unwrap();
    }

    // TODO
    /// Stops the loop, `wake` waking it up after the flag is set.
    pub fn stop<W: FnOnce()>(&self, wake: W) {
        self.stopped.store(true, Relaxed);
        wake();
    }
}

// TODO
/// A dedicated thread, named `hazarc_reclamation`, running the reclamation task of the domain `D`
/// with a [`ReclamationLoop`], see [`DelegatedReclamation::set_executor`] and
/// [`DelegatedReclamation::executor_reclaim`].
///
/// Dropping it stops the thread, without waiting for it, after its last reclamations; the
/// reclamation is then in-thread again.
#[cfg(feature = "thread-executor")]
#[must_use]
#[derive(Debug)]
pub struct ThreadExecutor<D: Domain> {
    executor: Arc<ReclamationLoop>,
    sender: SyncSender<()>,
    thread: Option<JoinHandle<()>>,
    _domain: PhantomData<D>,
}

#[cfg(feature = "thread-executor")]
impl<D: Domain> ThreadExecutor<D> {
    // TODO
    /// Spawns the thread, and sets it as the executor of the domain: the thread runs the
    /// reclamation task each time it is woken up, or after the maximal period if the task is not
    /// idle, but not before the minimal period since the previous call, see
    /// [`set_min_period`](Self::set_min_period) and [`set_max_period`](Self::set_max_period).
    ///
    /// # Panics
    ///
    /// Panics if an executor has already been set for the domain, if the OS fails to create the
    /// thread, as [`std::thread::spawn`], or if the periods are invalid, see
    /// [`ReclamationLoop::new`].
    ///
    /// # Examples
    ///
    /// ```rust
    /// use std::time::Duration;
    ///
    /// use hazarc::{domain::ThreadExecutor, DefaultDomain};
    ///
    /// let executor = ThreadExecutor::<DefaultDomain>::spawn_as_executor(
    ///     Duration::from_millis(10),
    ///     Duration::from_secs(2),
    /// );
    /// // ...
    /// executor.join().unwrap();
    /// ```
    pub fn spawn_as_executor(min_period: Duration, max_period: Duration) -> Self
    where
        D::Reclamation: DelegatedReclamation,
    {
        let executor = Arc::new(ReclamationLoop::new(min_period, max_period));
        let (sender, receiver) = mpsc::sync_channel(1);
        let waker = sender.clone();
        // TODO
        // Full: a wakeup is already pending; disconnected: the thread has ended
        D::reclamation()
            .set_executor(move || waker.try_send(()) != Err(TrySendError::Disconnected(())));
        let thread_executor = executor.clone();
        let thread = thread::Builder::new()
            .name("hazarc_reclamation".into())
            .spawn(move || {
                let _panic = panic_log();
                thread_executor.run_sync(
                    || D::reclamation().executor_reclaim::<D>(),
                    |timeout| {
                        let _ = match timeout {
                            Some(timeout) => receiver.recv_timeout(timeout).ok(),
                            None => receiver.recv().ok(),
                        };
                    },
                    std::time::Instant::now,
                );
            })
            .expect("the OS should be able to spawn the reclamation thread");
        Self {
            executor,
            sender,
            thread: Some(thread),
            _domain: PhantomData,
        }
    }
    // TODO
    /// Sets the minimal period since the previous call of the reclamation task, even when woken up,
    /// so that the bursts of wakeups don't make the reclamations, and their heavy barrier, follow
    /// one another, see [`ReclamationLoop::set_min_period`].
    pub fn set_min_period(&self, min_period: Duration) {
        self.executor.set_min_period(min_period);
    }

    // TODO
    /// Sets the period after which the reclamation task is called without wakeup, while it is not
    /// idle, i.e. while some Arcs are retired below the threshold or still protected, see
    /// [`ReclamationLoop::set_max_period`].
    pub fn set_max_period(&self, max_period: Duration) {
        self.executor.set_max_period(max_period);
    }

    // TODO
    /// Stops the thread, and waits for its last reclamations, returning the panic of the task, if
    /// any.
    pub fn join(mut self) -> thread::Result<()> {
        self.stop();
        self.thread.take().map_or(Ok(()), JoinHandle::join)
    }

    // TODO
    /// Stops the thread: blocking send, so the thread receives this wakeup after the flag, even if
    /// one is already pending; an error means the thread has ended.
    fn stop(&self) {
        self.executor.stop(|| {
            let _ = self.sender.send(());
        });
    }
}

#[cfg(feature = "thread-executor")]
impl<D: Domain> Drop for ThreadExecutor<D> {
    fn drop(&mut self) {
        self.stop();
    }
}

// TODO
/// A tokio task running the reclamation task of the domain `D` with a [`ReclamationLoop`], see
/// [`DelegatedReclamation::set_executor`] and [`DelegatedReclamation::executor_reclaim`].
///
/// The reclaimed Arcs are thus dropped in the runtime's context, and the reclamations are
/// scheduled cooperatively with the other tasks.
///
/// Dropping it stops the task, without waiting for it, after its last reclamations; the
/// reclamation is then in-thread again, as when the runtime is shut down.
#[cfg(feature = "tokio-executor")]
#[must_use]
#[derive(Debug)]
pub struct TokioExecutor<D: Domain> {
    executor: Arc<ReclamationLoop>,
    // TODO
    // Shared with the task and the waker, which uses the strong count, see `spawn_as_executor_on`
    notify: Arc<tokio::sync::Notify>,
    task: Option<tokio::task::JoinHandle<()>>,
    _domain: PhantomData<D>,
}

#[cfg(feature = "tokio-executor")]
impl<D: Domain> TokioExecutor<D> {
    // TODO
    /// Spawns the task on the current runtime, and sets it as the executor of the domain, see
    /// [`ThreadExecutor::spawn_as_executor`] (the periods follow the runtime's clock).
    ///
    /// # Panics
    ///
    /// Panics if called outside a tokio runtime, as [`tokio::spawn`], if an executor has already
    /// been set for the domain, or if the periods are invalid, see [`ReclamationLoop::new`].
    ///
    /// # Examples
    ///
    /// ```rust
    /// use std::time::Duration;
    ///
    /// use hazarc::{domain::TokioExecutor, DefaultDomain};
    ///
    /// # tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
    /// let executor = TokioExecutor::<DefaultDomain>::spawn_as_executor(
    ///     Duration::from_millis(10),
    ///     Duration::from_secs(2),
    /// );
    /// // ...
    /// executor.join().await.unwrap();
    /// # });
    /// ```
    pub fn spawn_as_executor(min_period: Duration, max_period: Duration) -> Self
    where
        D::Reclamation: DelegatedReclamation,
    {
        Self::spawn_as_executor_on(&tokio::runtime::Handle::current(), min_period, max_period)
    }

    // TODO
    /// Spawns the task on the given runtime, see [`spawn_as_executor`](Self::spawn_as_executor).
    ///
    /// # Panics
    ///
    /// Panics if an executor has already been set for the domain, or if the periods are invalid,
    /// see [`ReclamationLoop::new`].
    pub fn spawn_as_executor_on(
        runtime: &tokio::runtime::Handle,
        min_period: Duration,
        max_period: Duration,
    ) -> Self
    where
        D::Reclamation: DelegatedReclamation,
    {
        let executor = Arc::new(ReclamationLoop::new(min_period, max_period));
        let notify = Arc::new(tokio::sync::Notify::new());
        let (task_executor, task_notify) = (executor.clone(), notify.clone());
        let waker = notify.clone();
        D::reclamation().set_executor(move || {
            // TODO
            // A single permit is stored if the task doesn't wait, as a bounded channel. The `Arc` is
            // shared by the waker, the task and the handle: below 3, the task has ended (panicked,
            // or its runtime shut down) or the handle has been dropped, which stops the task
            if Arc::strong_count(&waker) <= 2 {
                return false;
            }
            waker.notify_one();
            true
        });
        let task = async move {
            let _panic = panic_log();
            let notify = &*task_notify;
            task_executor
                .run_async(
                    || D::reclamation().executor_reclaim::<D>(),
                    |timeout| async move {
                        match timeout {
                            Some(timeout) => {
                                let _ = tokio::time::timeout(timeout, notify.notified()).await;
                            }
                            None => notify.notified().await,
                        }
                    },
                    tokio::time::Instant::now,
                )
                .await;
        };
        Self {
            executor,
            notify,
            task: Some(runtime.spawn(task)),
            _domain: PhantomData,
        }
    }
    // TODO
    /// Sets the minimal period, see [`ThreadExecutor::set_min_period`].
    pub fn set_min_period(&self, min_period: Duration) {
        self.executor.set_min_period(min_period);
    }

    // TODO
    /// Sets the maximal period, see [`ThreadExecutor::set_max_period`].
    pub fn set_max_period(&self, max_period: Duration) {
        self.executor.set_max_period(max_period);
    }

    // TODO
    /// Stops the task, and waits for its last reclamations, returning the panic of the task, if
    /// any.
    pub async fn join(mut self) -> Result<(), tokio::task::JoinError> {
        self.stop();
        match self.task.take() {
            Some(task) => task.await,
            None => Ok(()),
        }
    }

    // TODO
    /// Stops the task: the flag, then a wakeup (a permit stored if the task doesn't wait).
    fn stop(&self) {
        self.executor.stop(|| self.notify.notify_one());
    }
}

#[cfg(feature = "tokio-executor")]
impl<D: Domain> Drop for TokioExecutor<D> {
    fn drop(&mut self) {
        self.stop();
    }
}

// TODO
/// Logs a panic of the executor's loop when dropped, e.g. of the drop of a reclaimed Arc: the
/// waker then returns `false`, and the reclamation is in-thread again.
#[cfg(any(feature = "thread-executor", feature = "tokio-executor"))]
fn panic_log() -> impl Drop {
    crate::utils::defer(|| {
        #[cfg(feature = "tracing")]
        if std::thread::panicking() {
            tracing::error!("reclamation executor panicked, the reclamation is in-thread again");
        }
    })
}

// TODO
/// Spawns the default executor of [`DefaultDomain`](crate::DefaultDomain) at its first wakeup, if
/// no executor is set: a [`TokioExecutor`] if called in a tokio runtime (`default-tokio-executor`
/// feature), otherwise a [`ThreadExecutor`] (`default-thread-executor` feature); without them,
/// returns `false` (in-thread reclamation). Called by `ThresholdReclamation::wake_executor` when no
/// executor is set; the next wakeups go through the waker set by `spawn_as_executor*`.
#[cfg(any(
    feature = "default-thread-executor",
    feature = "default-tokio-executor"
))]
pub(crate) fn wake_default_executor() -> bool {
    use std::{any::Any, boxed::Box};

    use crate::{msrv::sync::OnceLock, DefaultDomain};

    // TODO
    // The minimal period, see `ThreadExecutor::set_min_period`
    const MIN_PERIOD: Duration = Duration::from_millis(10);
    // TODO
    // The maximal period (folly's `kSyncTimePeriod`), see `ThreadExecutor::set_max_period`
    const MAX_PERIOD: Duration = Duration::from_secs(2);

    // TODO
    // Only kept alive, the executor being woken up by its waker
    static DEFAULT_EXECUTOR: OnceLock<Box<dyn Any + Send + Sync>> = OnceLock::new();
    // TODO
    // The executor's loop reclaims as soon as it starts, so the spawn is a wakeup; a concurrent
    // first wakeup waits for it in `get_or_init`
    #[cfg(feature = "default-tokio-executor")]
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        DEFAULT_EXECUTOR.get_or_init(|| {
            Box::new(TokioExecutor::<DefaultDomain>::spawn_as_executor_on(
                &runtime, MIN_PERIOD, MAX_PERIOD,
            ))
        });
        return true;
    }
    #[cfg(feature = "default-thread-executor")]
    {
        DEFAULT_EXECUTOR.get_or_init(|| {
            Box::new(ThreadExecutor::<DefaultDomain>::spawn_as_executor(
                MIN_PERIOD, MAX_PERIOD,
            ))
        });
        true
    }
    #[cfg(not(feature = "default-thread-executor"))]
    {
        #[cfg(feature = "tracing")]
        tracing::warn!("no tokio runtime to spawn the default reclamation executor in");
        false
    }
}

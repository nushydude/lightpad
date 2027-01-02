//! Disk access and other slow work off the UI thread.
//!
//! Most of it takes a few milliseconds, so the UI waits a moment for the result and goes on as if
//! it had done the work itself. Work that takes longer, such as a read from a share that is out of
//! reach, delivers its result as a `Job`.

use super::*;

/// How long the UI waits. Tests wait long enough for the result to be there every time.
pub(super) const QUICK: Duration = if cfg!(test) {
    Duration::from_secs(20)
} else {
    Duration::from_millis(150)
};

/// Sends jobs to the UI thread and executes background work on a small bounded thread pool.
#[derive(Clone)]
pub(super) struct Worker {
    send: Sender<Job>,
    notify: usize,
    ui: u32,
    pool: Arc<WorkerPool>,
}

const POOL_MAX_THREADS: usize = 4;
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

type PoolJob = Box<dyn FnOnce() + Send + 'static>;

struct PoolInner {
    queue: VecDeque<PoolJob>,
    threads: usize,
    idle: usize,
    shutdown: bool,
}

struct WorkerPool {
    max_threads: usize,
    idle_timeout: Duration,
    state: Arc<(Mutex<PoolInner>, Condvar)>,
    #[cfg(test)]
    spawned_total: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    live_threads: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    peak_live: Arc<std::sync::atomic::AtomicUsize>,
}

struct PoolThreadGuard {
    state: Arc<(Mutex<PoolInner>, Condvar)>,
    armed: bool,
    #[cfg(test)]
    live_threads: Arc<std::sync::atomic::AtomicUsize>,
}

impl PoolThreadGuard {
    fn disarm(mut self) {
        self.armed = false;
        #[cfg(test)]
        self.live_threads.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for PoolThreadGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut inner = self
            .state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.threads = inner.threads.saturating_sub(1);
        #[cfg(test)]
        self.live_threads.fetch_sub(1, Ordering::Relaxed);
    }
}

impl WorkerPool {
    fn new(max_threads: usize, idle_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            max_threads: max_threads.max(1),
            idle_timeout,
            state: Arc::new((
                Mutex::new(PoolInner {
                    queue: VecDeque::new(),
                    threads: 0,
                    idle: 0,
                    shutdown: false,
                }),
                Condvar::new(),
            )),
            #[cfg(test)]
            spawned_total: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            live_threads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            peak_live: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        })
    }

    fn execute(&self, job: PoolJob) -> bool {
        let (mutex, wake) = &*self.state;
        let should_spawn = {
            let mut inner = mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if inner.shutdown {
                return false;
            }
            inner.queue.push_back(job);
            if inner.idle > 0 {
                wake.notify_one();
                return true;
            }
            if inner.threads < self.max_threads {
                inner.threads += 1;
                true
            } else {
                false
            }
        };
        if !should_spawn {
            return true;
        }
        let state = Arc::clone(&self.state);
        let idle_timeout = self.idle_timeout;
        #[cfg(test)]
        let spawned_total = Arc::clone(&self.spawned_total);
        #[cfg(test)]
        let live_threads = Arc::clone(&self.live_threads);
        #[cfg(test)]
        let peak_live = Arc::clone(&self.peak_live);
        let spawned = thread::Builder::new()
            .name("lightpad-worker".into())
            .spawn(move || {
                #[cfg(test)]
                {
                    spawned_total.fetch_add(1, Ordering::Relaxed);
                    let live = live_threads.fetch_add(1, Ordering::Relaxed) + 1;
                    peak_live.fetch_max(live, Ordering::Relaxed);
                }
                let guard = PoolThreadGuard {
                    state: Arc::clone(&state),
                    armed: true,
                    #[cfg(test)]
                    live_threads,
                };
                loop {
                    let next_job = {
                        let (mutex, wake) = &*state;
                        let mut inner = mutex
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        loop {
                            if let Some(job) = inner.queue.pop_front() {
                                break Some(job);
                            }
                            if inner.shutdown {
                                inner.threads = inner.threads.saturating_sub(1);
                                break None;
                            }
                            inner.idle += 1;
                            let (wait_guard, timeout) = wake
                                .wait_timeout(inner, idle_timeout)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            inner = wait_guard;
                            inner.idle = inner.idle.saturating_sub(1);
                            if inner.queue.is_empty() && (timeout.timed_out() || inner.shutdown) {
                                inner.threads = inner.threads.saturating_sub(1);
                                break None;
                            }
                        }
                    };
                    let Some(job) = next_job else {
                        guard.disarm();
                        break;
                    };
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            });
        if spawned.is_err() {
            let mut inner = mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.threads = inner.threads.saturating_sub(1);
            if inner.threads == 0 {
                inner.queue.pop_back();
                return false;
            }
        }
        true
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        let (mutex, wake) = &*self.state;
        let mut inner = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.shutdown = true;
        drop(inner);
        wake.notify_all();
    }
}

fn shared_pool() -> Arc<WorkerPool> {
    static POOL: std::sync::OnceLock<Arc<WorkerPool>> = std::sync::OnceLock::new();
    Arc::clone(POOL.get_or_init(|| WorkerPool::new(POOL_MAX_THREADS, POOL_IDLE_TIMEOUT)))
}

enum Slot<T> {
    Working,
    Ready(T),
    /// The worker panicked or failed to spawn before delivering a result.
    Panicked,
    /// Nobody waits any more.
    Late,
}

/// Marks a `Slot::Working` as `Slot::Panicked` and wakes the waiter if the worker unwinds.
struct CompletionGuard<'a, T> {
    slot: &'a (Mutex<Slot<T>>, Condvar),
    finished: bool,
}

impl<T> CompletionGuard<'_, T> {
    fn disarm(mut self) {
        self.finished = true;
    }
}

impl<T> Drop for CompletionGuard<'_, T> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let (mutex, ready) = self.slot;
        let mut slot = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*slot, Slot::Working) {
            *slot = Slot::Panicked;
            drop(slot);
            ready.notify_one();
        }
    }
}

/// Work that has been started.
pub(super) struct Pending<T>(Arc<(Mutex<Slot<T>>, Condvar)>);

impl<T> Drop for Pending<T> {
    fn drop(&mut self) {
        let (mutex, _) = &*self.0;
        let mut slot = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*slot, Slot::Working) {
            *slot = Slot::Late;
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Makes all work of this thread come late.
    pub(super) static ALWAYS_LATE: Cell<bool> = const { Cell::new(false) };
}

impl App {
    pub(super) fn worker(&self) -> Worker {
        Worker {
            send: self.send.clone(),
            notify: self.notify_hwnd as usize,
            ui: self.main_thread,
            pool: shared_pool(),
        }
    }
}

impl Worker {
    pub(super) fn wake(&self) {
        let notify_hwnd = self.notify as HWND;
        unsafe {
            if !notify_hwnd.is_null() {
                PostMessageW(notify_hwnd, WORK_READY, 0, 0);
            } else {
                PostThreadMessageW(self.ui, WORK_READY, 0, 0);
            }
        }
    }

    pub(super) fn try_send(&self, job: Job) -> bool {
        if self.send.send(job).is_ok() {
            self.wake();
            true
        } else {
            false
        }
    }

    pub(super) fn send(&self, job: Job) {
        let _ = self.try_send(job);
    }

    /// Runs a fire-and-forget task on the bounded worker pool.
    pub(super) fn spawn(&self, work: impl FnOnce() + Send + 'static) -> bool {
        self.pool.execute(Box::new(work))
    }

    /// Runs `work` on the bounded worker pool. If its result comes too late for `Pending::wait`,
    /// it is sent as the job that `late` makes of it.
    pub(super) fn start<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
        late: impl FnOnce(T) -> Job + Send + 'static,
    ) -> Pending<T> {
        #[cfg(test)]
        let slot = if ALWAYS_LATE.get() {
            Slot::Late
        } else {
            Slot::Working
        };
        #[cfg(not(test))]
        let slot = Slot::Working;
        let shared = Arc::new((Mutex::new(slot), Condvar::new()));
        let theirs = Arc::clone(&shared);
        let worker = self.clone();
        let queued = self.pool.execute(Box::new(move || {
            let guard = CompletionGuard {
                slot: &theirs,
                finished: false,
            };
            let result = work();
            let (slot, ready) = &*theirs;
            let mut slot = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.disarm();
            if matches!(*slot, Slot::Late) {
                drop(slot);
                worker.send(late(result));
            } else {
                *slot = Slot::Ready(result);
                drop(slot);
                ready.notify_one();
            }
        }));
        if !queued {
            let (slot, ready) = &*shared;
            let mut slot = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = Slot::Panicked;
            drop(slot);
            ready.notify_one();
        }
        Pending(shared)
    }

    /// The result of `work` if it is quick. Otherwise the job made by `late` follows.
    pub(super) fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
        late: impl FnOnce(T) -> Job + Send + 'static,
    ) -> Option<T> {
        self.start(work, late).wait(Instant::now() + QUICK)
    }
}

impl<T> Pending<T> {
    /// The result if it is there by `until`. Otherwise it will arrive as a job.
    pub(super) fn wait(self, until: Instant) -> Option<T> {
        let (slot, ready) = &*self.0;
        let left = until.saturating_duration_since(Instant::now());
        let guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut slot, _) = ready
            .wait_timeout_while(guard, left, |slot| matches!(slot, Slot::Working))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match std::mem::replace(&mut *slot, Slot::Late) {
            Slot::Ready(result) => Some(result),
            Slot::Working | Slot::Panicked | Slot::Late => None,
        }
    }
}

/// A deadline for several results that are waited for together.
pub(super) fn soon() -> Instant {
    Instant::now() + QUICK * 5
}

#[cfg(test)]
impl Worker {
    pub(super) fn for_test(send: Sender<Job>) -> Self {
        Self {
            send,
            notify: 0,
            ui: 0,
            pool: WorkerPool::new(POOL_MAX_THREADS, Duration::from_secs(2)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panicking_worker_wakes_waiter_immediately() {
        let (send, _recv) = mpsc::channel();
        let worker = Worker::for_test(send);
        let start = Instant::now();
        let pending = worker.start(
            || -> usize {
                thread::sleep(Duration::from_millis(20));
                panic!("boom");
            },
            |_| unreachable!("panicked work must not send late job"),
        );
        let result = pending.wait(start + Duration::from_secs(10));
        assert_eq!(result, None);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn dropping_pending_marks_slot_late_and_delivers_job() {
        let (send, recv) = mpsc::channel();
        let worker = Worker::for_test(send);
        let (tx_go, rx_go) = mpsc::channel();
        let pending = worker.start(
            move || {
                let _ = rx_go.recv();
                42usize
            },
            |_| Job::RevealFailed {
                window: 7,
                path: PathBuf::from("late"),
            },
        );
        drop(pending);
        let _ = tx_go.send(());
        let job = recv.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(job, Job::RevealFailed { window: 7, .. }));
    }

    #[test]
    fn wait_handles_poisoned_mutex() {
        let shared = Arc::new((Mutex::new(Slot::<usize>::Ready(99)), Condvar::new()));
        let clone = Arc::clone(&shared);
        let _ = thread::spawn(move || {
            let _guard = clone.0.lock().unwrap();
            panic!("poison slot");
        })
        .join();
        let pending = Pending(shared);
        assert_eq!(
            pending.wait(Instant::now() + Duration::from_secs(1)),
            Some(99)
        );
    }

    #[test]
    fn bounded_pool_reuses_threads_and_caps_concurrency() {
        use std::sync::atomic::AtomicUsize;

        let (send, _recv) = mpsc::channel();
        let worker = Worker::for_test(send);
        let done = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let peak_active = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = mpsc::channel();
        const JOBS: usize = 24;

        for _ in 0..JOBS {
            let done = Arc::clone(&done);
            let active = Arc::clone(&active);
            let peak_active = Arc::clone(&peak_active);
            let done_tx = done_tx.clone();
            assert!(worker.spawn(move || {
                let now = active.fetch_add(1, Ordering::Relaxed) + 1;
                peak_active.fetch_max(now, Ordering::Relaxed);
                thread::sleep(Duration::from_millis(10));
                active.fetch_sub(1, Ordering::Relaxed);
                if done.fetch_add(1, Ordering::Relaxed) + 1 == JOBS {
                    let _ = done_tx.send(());
                }
            }));
        }
        drop(done_tx);
        done_rx.recv_timeout(Duration::from_secs(10)).unwrap();

        assert_eq!(done.load(Ordering::Relaxed), JOBS);
        assert!(peak_active.load(Ordering::Relaxed) <= POOL_MAX_THREADS);
        assert!(worker.pool.peak_live.load(Ordering::Relaxed) <= POOL_MAX_THREADS);
        assert!(worker.pool.spawned_total.load(Ordering::Relaxed) <= POOL_MAX_THREADS);
        assert!(worker.pool.spawned_total.load(Ordering::Relaxed) >= 1);
    }

    #[test]
    fn pool_timeout_does_not_strand_concurrent_job_and_rejects_after_shutdown() {
        let pool = WorkerPool::new(1, Duration::from_millis(15));
        let (tx, rx) = mpsc::channel();
        for i in 0..16usize {
            let tx = tx.clone();
            assert!(pool.execute(Box::new(move || {
                let _ = tx.send(i);
            })));
            thread::sleep(Duration::from_millis(14));
        }
        for _ in 0..16 {
            rx.recv_timeout(Duration::from_secs(2))
                .expect("job must not be stranded on idle-timeout exit");
        }
        {
            let mut inner = pool.state.0.lock().unwrap();
            inner.shutdown = true;
        }
        assert!(!pool.execute(Box::new(|| {})));
    }
}

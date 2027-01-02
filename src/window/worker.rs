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

/// Sends jobs to the UI thread.
#[derive(Clone)]
pub(super) struct Worker {
    send: Sender<Job>,
    notify: usize,
    ui: u32,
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

    /// Runs `work` on a thread. If its result comes too late for `Pending::wait`, it is sent as the
    /// job that `late` makes of it.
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
        let spawned = thread::Builder::new().spawn(move || {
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
        });
        if spawned.is_err() {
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
}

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
    /// Nobody waits any more.
    Late,
}

/// Work that has been started.
pub(super) struct Pending<T>(Arc<(Mutex<Slot<T>>, Condvar)>);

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
        thread::spawn(move || {
            let result = work();
            let (slot, ready) = &*theirs;
            let mut slot = slot.lock().unwrap();
            if matches!(*slot, Slot::Late) {
                drop(slot);
                worker.send(late(result));
            } else {
                *slot = Slot::Ready(result);
                ready.notify_one();
            }
        });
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
        let (mut slot, _) = ready
            .wait_timeout_while(slot.lock().unwrap(), left, |slot| {
                matches!(slot, Slot::Working)
            })
            .unwrap();
        match std::mem::replace(&mut *slot, Slot::Late) {
            Slot::Ready(result) => Some(result),
            Slot::Working | Slot::Late => None,
        }
    }
}

/// A deadline for several results that are waited for together.
pub(super) fn soon() -> Instant {
    Instant::now() + QUICK * 5
}

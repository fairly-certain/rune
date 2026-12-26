mod read_worker;

#[allow(unused_imports)]
pub(crate) use read_worker::*;

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{JoinHandle, ThreadId};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
    /// Parked, waiting for a submission.
    Idle,
    /// A submission arrived while parked; the worker has not entered its poll loop yet.
    Pending,
    /// The worker is inside its poll loop; `rewake` marks a submission that arrived mid-poll.
    Polling { rewake: bool },
    /// Worker exited (or failed to spawn) after dropping its poll closure and device; never poll again.
    Stopped,
}

struct WorkerState {
    signal: Signal,
    /// Number of submitted GPU command buffers whose `addCompletedHandler:` wake was armed via
    /// [`CompletionSlot::try_begin_arm`] and has not yet fired. Defers `exit_when_idle` while
    /// non-zero so an empty frame cannot retire the worker before an armed final frame completes.
    armed_pending: usize,
    /// When true, the worker exits cleanly instead of parking in `Signal::Idle` once the current
    /// poll observes `PollStatus::QueueEmpty` with no pending rewake and `armed_pending == 0`.
    exit_when_idle: bool,
    /// When true, immediate shutdown was requested (or the worker is unwinding/exiting); `run_loop`
    /// returns promptly and only `ExitGuard::drop` transitions `signal` to `Signal::Stopped` after
    /// dropping `poll` and its `Device`.
    stop_requested: bool,
}

struct Shared {
    state: Mutex<WorkerState>,
    condvar: Condvar,
}

/// Coalesced wakeup handle for [`CompletionWorker`]. Holding a clone (for example inside a GPU
/// completion callback) never prevents [`CompletionWorker::stop`] from joining the thread.
#[derive(Clone)]
pub(crate) struct CompletionWake {
    shared: Arc<Shared>,
}

impl CompletionWake {
    /// Wakes the completion worker for a new submission, cancelling any pending idle retirement.
    pub(crate) fn wake(&self) {
        self.wake_inner(true, false);
    }

    /// Wakes the completion worker from an in-flight GPU completion callback (e.g. a deferred
    /// timestamp resolve) so it drains the follow-up work WITHOUT cancelling a pending
    /// `exit_when_idle` retirement request.
    pub(crate) fn wake_for_callback(&self) {
        self.wake_inner(false, false);
    }

    /// Consumes one armed GPU submission wake (from Metal's `addCompletedHandler:`) and wakes the
    /// worker even from `Signal::Idle` WITHOUT cancelling a pending `exit_when_idle` retirement.
    pub(crate) fn wake_for_armed(&self) {
        self.wake_inner(false, true);
    }

    /// Reverts a preceding `try_begin_arm` when `arm_held_completion_wake` returned `false`.
    pub(crate) fn cancel_arm(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.armed_pending = state.armed_pending.saturating_sub(1);
    }

    /// Wakes an actively polling worker (e.g. from Metal's `addCompletedHandler:`) so it exits
    /// any backoff sleep immediately without cancelling `exit_when_idle` or waking an `Idle`
    /// worker on unrelated GPU submissions.
    pub(crate) fn wake_if_active(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stop_requested {
            return;
        }
        if matches!(state.signal, Signal::Polling { rewake: false }) {
            state.signal = Signal::Polling { rewake: true };
            self.shared.condvar.notify_one();
        }
    }

    fn wake_inner(&self, clear_exit: bool, consume_arm: bool) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if consume_arm {
            state.armed_pending = state.armed_pending.saturating_sub(1);
        }
        if state.stop_requested {
            return;
        }
        match state.signal {
            Signal::Idle => {
                if clear_exit {
                    state.exit_when_idle = false;
                }
                state.signal = Signal::Pending;
                self.shared.condvar.notify_one();
            }
            Signal::Polling { rewake: false } => {
                if clear_exit {
                    state.exit_when_idle = false;
                }
                state.signal = Signal::Polling { rewake: true };
                self.shared.condvar.notify_one();
            }
            Signal::Polling { rewake: true } | Signal::Pending => {
                if clear_exit {
                    state.exit_when_idle = false;
                }
            }
            Signal::Stopped => {}
        }
    }

    /// Waits until `CompletionWorker::stop` (or worker exit) has requested shutdown.
    #[cfg(test)]
    pub(crate) fn wait_stopping(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while !state.stop_requested && state.signal != Signal::Stopped {
            state = self
                .shared
                .condvar
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits until worker exit (`ExitGuard::drop`) has dropped the poll closure/device and
    /// transitioned the signal to `Stopped`.
    #[cfg(test)]
    pub(crate) fn wait_stopped(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.signal != Signal::Stopped {
            state = self
                .shared
                .condvar
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits until the worker has parked in `Signal::Idle` (or stopped).
    #[cfg(test)]
    pub(crate) fn wait_idle(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while !matches!(state.signal, Signal::Idle | Signal::Stopped) {
            state = self
                .shared
                .condvar
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Work a completion callback has to submit, parked until it may be. A callback runs on
/// whichever thread polls the device, usually the completion thread, and a submission from
/// there that lands while the window's thread configures a surface makes wgpu refuse the
/// configuration (`rune_gpu::configure`). So nothing is submitted from a callback directly: it
/// parks the work here and flushes, and what a configure kept back the completion thread
/// flushes once the configure is done.
pub(crate) struct Parked<T> {
    waiting: Mutex<Vec<T>>,
}

impl<T> Default for Parked<T> {
    fn default() -> Self {
        Self {
            waiting: Mutex::new(Vec::new()),
        }
    }
}

impl<T> Parked<T> {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_empty(&self) -> bool {
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    pub(crate) fn park(&self, work: T) {
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(work);
    }

    /// Hands everything parked to `submit`, in the order it was parked, unless `gate` says a
    /// surface is being configured. True when nothing is left parked.
    pub(crate) fn flush(
        &self,
        gate: &rune_gpu::configure::Gate,
        submit: impl FnOnce(Vec<T>),
    ) -> bool {
        if self
            .waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            return true;
        }
        gate.try_submit(|| {
            let work = std::mem::take(&mut *self.waiting.lock().unwrap_or_else(|e| e.into_inner()));
            if !work.is_empty() {
                submit(work);
            }
        })
        .is_some()
    }
}

/// A frame's timestamp resolve and the queue it goes to, held weakly: a renderer that is gone
/// resolves nothing.
pub(crate) type Resolve = (std::sync::Weak<rune_gpu::Queue>, rune_gpu::CommandBuffer);

impl Parked<Resolve> {
    /// Submits the parked resolves unless a surface is being configured; true when none is left.
    pub(crate) fn submit(&self) -> bool {
        self.flush(rune_gpu::configure::gate(), |resolves| {
            for (queue, resolve) in resolves {
                if let Some(queue) = queue.upgrade() {
                    queue.submit([resolve]);
                }
            }
        })
    }
}

/// Marks the worker `Stopped` on every thread exit path (normal stop, lost device, or panic
/// unwind) so no waiter can hang.
struct ExitGuard(Arc<Shared>);

impl Drop for ExitGuard {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        state.stop_requested = true;
        state.signal = Signal::Stopped;
        self.0.condvar.notify_all();
    }
}

/// Background thread that polls a `rune_gpu::Device` after video submissions so completion callbacks
/// fire even after the window goes idle, and stops cleanly before the device is torn down.
pub(crate) struct CompletionWorker {
    wake: CompletionWake,
    thread: Option<JoinHandle<()>>,
    worker_tid: Option<ThreadId>,
}

#[cfg(test)]
type BackoffHook = Box<dyn FnMut(Duration) -> Duration + Send>;

/// Bounded wait chunk on native Vulkan so `CompletionWorker::stop()` always exits promptly even
/// while a long-running GPU submission remains in flight.
const VULKAN_WAIT_TIMEOUT: Duration = Duration::from_millis(8);

impl CompletionWorker {
    /// Polls `device` after each wakeup (using a bounded lock-free semaphore/fence wait on native
    /// Vulkan, and event-driven `addCompletedHandler:` wakeup on native Metal), and submits the
    /// resolves a surface configure kept back (`Parked`) once it may: while one is still parked
    /// the device counts as busy, so the worker comes back for it instead of going idle.
    pub(crate) fn spawn(device: rune_gpu::Device, resolves: Arc<Parked<Resolve>>) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(WorkerState {
                signal: Signal::Idle,
                armed_pending: 0,
                exit_when_idle: false,
                stop_requested: false,
            }),
            condvar: Condvar::new(),
        });
        // Register synchronously before spawning so any `commit_pending` immediately after
        // `CompletionSlot::wake()` (e.g. `Queue::present`) already observes the listener.
        let wake_guard = {
            let wake = CompletionWake {
                shared: shared.clone(),
            };
            rune_gpu::register_completion_wake(&device, Arc::new(move || wake.wake_if_active()))
        };
        Self::spawn_with_shared(
            shared,
            wake_guard,
            move || {
                let submitted = resolves.submit();
                let status = if submitted {
                    rune_gpu::poll_or_wait_completion(&device, VULKAN_WAIT_TIMEOUT)?
                } else {
                    rune_gpu::health::poll(&device, rune_gpu::PollType::Poll)?
                };
                Ok(if submitted {
                    status
                } else {
                    rune_gpu::PollStatus::Poll
                })
            },
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn spawn_with(
        poll: impl FnMut() -> Result<rune_gpu::PollStatus, rune_gpu::health::PollFailed>
        + Send
        + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(WorkerState {
                signal: Signal::Idle,
                armed_pending: 0,
                exit_when_idle: false,
                stop_requested: false,
            }),
            condvar: Condvar::new(),
        });
        Self::spawn_with_shared(shared, None, poll, None)
    }

    #[cfg(test)]
    pub(crate) fn spawn_with_backoff(
        poll: impl FnMut() -> Result<rune_gpu::PollStatus, rune_gpu::health::PollFailed>
        + Send
        + 'static,
        on_backoff: impl FnMut(Duration) -> Duration + Send + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(WorkerState {
                signal: Signal::Idle,
                armed_pending: 0,
                exit_when_idle: false,
                stop_requested: false,
            }),
            condvar: Condvar::new(),
        });
        Self::spawn_with_shared(shared, None, poll, Some(Box::new(on_backoff)))
    }

    fn spawn_with_shared(
        shared: Arc<Shared>,
        wake_guard: Option<rune_gpu::CompletionWakeGuard>,
        #[allow(unused_mut)]
        mut poll: impl FnMut() -> Result<rune_gpu::PollStatus, rune_gpu::health::PollFailed>
        + Send
        + 'static,
        #[cfg(test)] on_backoff: Option<BackoffHook>,
    ) -> Self {
        let worker_shared = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("rune-video-completion".into())
            .spawn(move || {
                // Declared first so `_wake_guard` unregisters and `poll` (with its
                // `rune_gpu::Device`) drops before `ExitGuard::drop` transitions to `Stopped`
                // and notifies waiters, on both normal exit and panic unwind.
                let _exit = ExitGuard(worker_shared.clone());
                let mut poll = poll;
                let _wake_guard = wake_guard;
                run_loop(
                    &worker_shared,
                    &mut poll,
                    #[cfg(test)]
                    on_backoff,
                );
                drop(_wake_guard);
                drop(poll);
            });
        Self::from_spawn_result(shared, spawned)
    }

    #[cfg(test)]
    pub(crate) fn from_spawn_result_for_test(spawned: std::io::Result<JoinHandle<()>>) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(WorkerState {
                signal: Signal::Idle,
                armed_pending: 0,
                exit_when_idle: false,
                stop_requested: false,
            }),
            condvar: Condvar::new(),
        });
        Self::from_spawn_result(shared, spawned)
    }

    fn from_spawn_result(shared: Arc<Shared>, spawned: std::io::Result<JoinHandle<()>>) -> Self {
        let (thread, worker_tid) = match spawned {
            Ok(thread) => {
                let tid = thread.thread().id();
                (Some(thread), Some(tid))
            }
            Err(err) => {
                static LOGGED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("rune: couldn't spawn video completion thread: {err}");
                }
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                state.stop_requested = true;
                state.signal = Signal::Stopped;
                shared.condvar.notify_all();
                (None, None)
            }
        };
        Self {
            wake: CompletionWake { shared },
            thread,
            worker_tid,
        }
    }

    pub(crate) fn wake(&self) {
        self.wake.wake();
    }

    /// Wakes the worker if it is still live; returns `false` if shutdown was requested or the
    /// thread has already stopped.
    pub(crate) fn try_wake(&self) -> bool {
        let mut state = self
            .wake
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.stop_requested {
            return false;
        }
        match state.signal {
            Signal::Idle => {
                state.exit_when_idle = false;
                state.signal = Signal::Pending;
                self.wake.shared.condvar.notify_one();
                true
            }
            Signal::Polling { rewake: false } => {
                state.exit_when_idle = false;
                state.signal = Signal::Polling { rewake: true };
                self.wake.shared.condvar.notify_one();
                true
            }
            Signal::Polling { rewake: true } | Signal::Pending => {
                state.exit_when_idle = false;
                true
            }
            Signal::Stopped => false,
        }
    }

    /// Ensures the worker is live and cancels any pending `exit_when_idle` WITHOUT waking an
    /// `Idle` worker or forcing a rewake. Returns `false` if shutdown was requested or the thread
    /// has already stopped.
    pub(crate) fn try_prepare(&self) -> bool {
        let mut state = self
            .wake
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.stop_requested || state.signal == Signal::Stopped {
            return false;
        }
        state.exit_when_idle = false;
        true
    }

    /// Records a pending armed GPU completion before calling `arm_held_completion_wake`, preventing
    /// `retire_when_idle` from exiting the worker in the window before Metal completes. Returns
    /// `false` if the worker is stopping/stopped (caller should fall back to `wake()`).
    pub(crate) fn try_begin_arm(&self) -> bool {
        let mut state = self
            .wake
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.stop_requested || state.signal == Signal::Stopped {
            return false;
        }
        let Some(next) = state.armed_pending.checked_add(1) else {
            return false;
        };
        state.armed_pending = next;
        true
    }

    #[cfg(test)]
    pub(crate) fn is_idle(&self) -> bool {
        self.wake
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .signal
            == Signal::Idle
    }

    #[cfg(test)]
    pub(crate) fn armed_pending(&self) -> usize {
        self.wake
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .armed_pending
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.wake
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .signal
            == Signal::Stopped
    }

    fn is_exiting(&self) -> bool {
        let state = self
            .wake
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.stop_requested || state.signal == Signal::Stopped
    }

    /// Requests immediate exit for an idle/stopped worker with no armed submissions pending
    /// (returning `true` so the caller can stop/join it without blocking), or marks the worker to
    /// exit once its active poll and all armed submissions drain.
    pub(crate) fn request_exit_when_idle(&self) -> bool {
        let mut state = self
            .wake
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.stop_requested || state.signal == Signal::Stopped {
            return true;
        }
        match state.signal {
            Signal::Idle if state.armed_pending == 0 => {
                state.stop_requested = true;
                self.wake.shared.condvar.notify_all();
                true
            }
            Signal::Idle | Signal::Pending | Signal::Polling { .. } => {
                state.exit_when_idle = true;
                false
            }
            Signal::Stopped => true,
        }
    }

    /// Drops the `JoinHandle` without joining (`pthread_detach` on Unix so the OS/glibc can reap
    /// the thread and its stack once the thread exits). `Self::stop` still fences on
    /// `Signal::Stopped` via `Self::worker_tid` before device teardown.
    pub(crate) fn detach_handle(&mut self) {
        drop(self.thread.take());
    }

    #[cfg(test)]
    pub(crate) fn has_join_handle(&self) -> bool {
        self.thread.is_some()
    }

    pub(crate) fn waker(&self) -> CompletionWake {
        self.wake.clone()
    }

    /// Waits until the worker has taken a pending wakeup and entered its polling loop (or
    /// stopped).
    #[cfg(test)]
    pub(crate) fn wait_polling(&self) {
        let mut state = self
            .wake
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while state.signal == Signal::Pending && !state.stop_requested {
            state = self
                .wake
                .shared
                .condvar
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Signals the worker to stop and waits until it exits (joining its handle, or waiting on
    /// `Signal::Stopped` after `detach_handle`) so no poll can race device teardown.
    /// Idempotent, unwind-safe, and safe if dropped from a callback running on the worker thread
    /// itself (in which case it signals stop without self-joining or self-waiting).
    pub(crate) fn stop(&mut self) {
        {
            let mut state = self
                .wake
                .shared
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            state.stop_requested = true;
            self.wake.shared.condvar.notify_all();
        }
        let current = std::thread::current().id();
        if let Some(handle) = self.thread.take() {
            if handle.thread().id() != current {
                handle.join().ok();
            }
        } else if self.worker_tid.is_some_and(|id| id != current) {
            let mut state = self
                .wake
                .shared
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while state.signal != Signal::Stopped {
                state = self
                    .wake
                    .shared
                    .condvar
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
    }
}

impl Drop for CompletionWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Lazily-spawned [`CompletionWorker`] slot. Spawns `"rune-video-completion"` only on the first
/// [`Self::wake`] or [`Self::waker`] call, and stops/joins the idle worker on
/// [`Self::retire_when_idle`], [`Self::stop`], or [`Drop`].
pub(crate) struct CompletionSlot {
    device: rune_gpu::Device,
    resolves: Arc<Parked<Resolve>>,
    worker: Mutex<Option<CompletionWorker>>,
}

pub(crate) fn prepare_slot(
    worker: &Mutex<Option<CompletionWorker>>,
    spawn: impl FnOnce() -> CompletionWorker,
) {
    let dead = {
        let mut slot = worker.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = slot.as_ref()
            && existing.try_prepare()
        {
            return;
        }
        let prev = slot.take();
        let next = spawn();
        *slot = Some(next);
        prev
    };
    drop(dead);
}

impl CompletionSlot {
    pub(crate) fn new(device: rune_gpu::Device, resolves: Arc<Parked<Resolve>>) -> Self {
        Self {
            device,
            resolves,
            worker: Mutex::new(None),
        }
    }

    /// Ensures a live, completion-wake-registered worker exists and cancels any pending
    /// `exit_when_idle` WITHOUT waking it into `Signal::Pending`. Call immediately before
    /// `Queue::submit` so Metal's `commit_pending` always observes the listener on the very first
    /// submission and after idle retirement.
    pub(crate) fn prepare(&self) {
        prepare_slot(&self.worker, || {
            CompletionWorker::spawn(self.device.clone(), self.resolves.clone())
        });
    }

    /// Records a pending armed GPU completion and returns the exact owning worker's
    /// [`CompletionWake`] handle so `arm_held_completion_wake` wakes only this worker when the
    /// armed command buffer completes.
    pub(crate) fn try_begin_arm(&self) -> Option<CompletionWake> {
        let slot = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        let worker = slot.as_ref()?;
        worker.try_begin_arm().then(|| worker.waker())
    }

    pub(crate) fn wake(&self) {
        let dead = {
            let mut slot = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(worker) = slot.as_ref()
                && worker.try_wake()
            {
                return;
            }
            let prev = slot.take();
            let next = CompletionWorker::spawn(self.device.clone(), self.resolves.clone());
            next.wake();
            *slot = Some(next);
            prev
        };
        drop(dead);
    }

    pub(crate) fn waker(&self) -> CompletionWake {
        let (waker, dead) = {
            let mut slot = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(worker) = slot.as_ref()
                && !worker.is_exiting()
            {
                return worker.waker();
            }
            let prev = slot.take();
            let next = CompletionWorker::spawn(self.device.clone(), self.resolves.clone());
            let waker = next.waker();
            *slot = Some(next);
            (waker, prev)
        };
        drop(dead);
        waker
    }

    /// Stops and joins the completion thread when idle (or prunes an already-stopped slot), or
    /// marks an in-flight poll to exit on `QueueEmpty` and detaches its `JoinHandle` so the
    /// OS/glibc can reap the thread and its stack once it exits.
    pub(crate) fn retire_when_idle(&self) {
        let to_stop = {
            let mut slot = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            let take = match slot.as_mut() {
                Some(worker) if worker.is_stopped() || worker.request_exit_when_idle() => true,
                Some(worker) => {
                    worker.detach_handle();
                    false
                }
                None => false,
            };
            if take { slot.take() } else { None }
        };
        if let Some(mut worker) = to_stop {
            worker.stop();
        }
    }

    pub(crate) fn stop(&mut self) {
        let worker = self
            .worker
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut worker) = worker {
            worker.stop();
        }
    }

    pub(crate) fn is_spawned(&self) -> bool {
        self.worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|w| !w.is_stopped())
    }

    #[cfg(all(test, target_vendor = "apple", feature = "metal-backend"))]
    pub(crate) fn is_idle(&self) -> bool {
        self.worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(CompletionWorker::is_idle)
    }

    #[cfg(test)]
    pub(crate) fn wait_polling(&self) {
        let shared = {
            let slot = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            slot.as_ref().map(|w| w.wake.shared.clone())
        };
        if let Some(shared) = shared {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while state.signal == Signal::Pending && !state.stop_requested {
                state = shared
                    .condvar
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
    }
}

impl Drop for CompletionSlot {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Explicit polling backoff tier while GPU work remains in flight (`1 ms -> 4 ms -> 8 ms`),
/// avoiding continuous 1 kHz `device.poll(Poll)` lock contention on D3D12 while still retiring
/// quick completions within 1 ms of a fresh wakeup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum BackoffState {
    #[default]
    Fast1Ms,
    Medium4Ms,
    Slow8Ms,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackoffEvent {
    /// Fresh wakeup from `Idle` or a `QueueEmpty` rewake boundary.
    Reset,
    /// `device.poll(Poll)` observed GPU work still in flight.
    BusyPoll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackoffEffect {
    None,
    Sleep(Duration),
}

#[inline]
pub(crate) fn step_backoff(state: &mut BackoffState, event: BackoffEvent) -> BackoffEffect {
    match (*state, event) {
        (_, BackoffEvent::Reset) => {
            *state = BackoffState::Fast1Ms;
            BackoffEffect::None
        }
        (BackoffState::Fast1Ms, BackoffEvent::BusyPoll) => {
            *state = BackoffState::Medium4Ms;
            BackoffEffect::Sleep(Duration::from_millis(1))
        }
        (BackoffState::Medium4Ms, BackoffEvent::BusyPoll) => {
            *state = BackoffState::Slow8Ms;
            BackoffEffect::Sleep(Duration::from_millis(4))
        }
        (BackoffState::Slow8Ms, BackoffEvent::BusyPoll) => {
            BackoffEffect::Sleep(Duration::from_millis(8))
        }
    }
}

fn run_loop(
    shared: &Shared,
    poll: &mut impl FnMut() -> Result<rune_gpu::PollStatus, rune_gpu::health::PollFailed>,
    #[cfg(test)] mut on_backoff: Option<BackoffHook>,
) {
    // Non-blocking polls release backend locks before sleeping in `condvar.wait_timeout_while`.
    // Native Vulkan returns `PollStatus::WaitSucceeded` after a bounded lock-free semaphore/fence
    // wait, looping directly without adding extra backoff sleep. Wakeups are coalesced; the final
    // frame still completes after the window goes idle. A lost device stops the worker immediately.
    let mut backoff = BackoffState::default();
    loop {
        {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while state.signal == Signal::Idle && !state.stop_requested {
                state = shared
                    .condvar
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
            if state.stop_requested || state.signal == Signal::Stopped {
                return;
            }
            match state.signal {
                Signal::Pending => {
                    state.signal = Signal::Polling { rewake: false };
                    shared.condvar.notify_all();
                }
                Signal::Polling { .. } | Signal::Idle | Signal::Stopped => unreachable!(),
            }
        }
        let _ = step_backoff(&mut backoff, BackoffEvent::Reset);
        loop {
            match poll() {
                Ok(rune_gpu::PollStatus::QueueEmpty) => {
                    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.stop_requested || state.signal == Signal::Stopped {
                        return;
                    }
                    match state.signal {
                        Signal::Polling { rewake: true } => {
                            state.signal = Signal::Polling { rewake: false };
                            drop(state);
                            let _ = step_backoff(&mut backoff, BackoffEvent::Reset);
                        }
                        Signal::Polling { rewake: false } => {
                            if state.exit_when_idle && state.armed_pending == 0 {
                                state.stop_requested = true;
                                return;
                            }
                            state.signal = Signal::Idle;
                            #[cfg(test)]
                            shared.condvar.notify_all();
                            break;
                        }
                        Signal::Idle | Signal::Pending | Signal::Stopped => unreachable!(),
                    }
                }
                Ok(rune_gpu::PollStatus::WaitSucceeded) => {
                    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.stop_requested || state.signal == Signal::Stopped {
                        return;
                    }
                    match state.signal {
                        Signal::Polling { rewake: true } => {
                            state.signal = Signal::Polling { rewake: false };
                        }
                        Signal::Polling { rewake: false } => {}
                        Signal::Idle | Signal::Pending | Signal::Stopped => unreachable!(),
                    }
                    drop(state);
                    let _ = step_backoff(&mut backoff, BackoffEvent::Reset);
                }
                Ok(_) => {
                    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.stop_requested || state.signal == Signal::Stopped {
                        return;
                    }
                    match state.signal {
                        Signal::Polling { rewake: true } => {
                            state.signal = Signal::Polling { rewake: false };
                            drop(state);
                            let _ = step_backoff(&mut backoff, BackoffEvent::Reset);
                            continue;
                        }
                        Signal::Polling { rewake: false } => {}
                        Signal::Idle | Signal::Pending | Signal::Stopped => unreachable!(),
                    }
                    let BackoffEffect::Sleep(wait_for) =
                        step_backoff(&mut backoff, BackoffEvent::BusyPoll)
                    else {
                        unreachable!()
                    };
                    #[cfg(test)]
                    let wait_for = match on_backoff.as_mut() {
                        Some(hook) => hook(wait_for),
                        None => wait_for,
                    };
                    let (mut state, _) = shared
                        .condvar
                        .wait_timeout_while(state, wait_for, |s| {
                            !s.stop_requested
                                && matches!(s.signal, Signal::Polling { rewake: false })
                        })
                        .unwrap_or_else(|e| e.into_inner());
                    if state.stop_requested || state.signal == Signal::Stopped {
                        return;
                    }
                    match state.signal {
                        Signal::Polling { rewake: true } => {
                            state.signal = Signal::Polling { rewake: false };
                            drop(state);
                            let _ = step_backoff(&mut backoff, BackoffEvent::Reset);
                        }
                        Signal::Polling { rewake: false } => {}
                        Signal::Idle | Signal::Pending | Signal::Stopped => unreachable!(),
                    }
                }
                Err(_) => {
                    shared
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .stop_requested = true;
                    return;
                }
            }
        }
    }
}

//! Leaf-lock registry of event-driven GPU completion wakeup callbacks.
//!
//! Rune's native Metal backend attaches `MTLCommandBuffer::addCompletedHandler:` when at least
//! one listener (such as `rune-media-surface`'s `CompletionWorker`) is registered, waking the
//! worker directly on GPU completion without acquiring `metal::Shared::state` or waiting out
//! polling backoff timers.

#![forbid(unsafe_code)]

use std::cell::Cell;
use std::sync::Arc;
#[cfg(any(
    test,
    all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    )
))]
use std::sync::Mutex;
#[cfg(any(
    test,
    all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    )
))]
use std::sync::atomic::AtomicU64;
#[cfg(any(test, all(target_vendor = "apple", feature = "metal-backend")))]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(any(
    test,
    all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    )
))]
use rune_alloc::SmallBuf;

/// RAII guard unregistering a callback installed via [`register_completion_wake`].
#[doc(hidden)]
pub struct CompletionWakeGuard {
    #[cfg(all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    ))]
    wakes: Arc<CompletionWakes>,
    #[cfg(all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    ))]
    id: u64,
    _private: (),
}

impl Drop for CompletionWakeGuard {
    fn drop(&mut self) {
        #[cfg(all(
            target_vendor = "apple",
            feature = "metal-backend",
            not(feature = "test-gpu-noop")
        ))]
        self.wakes.unregister(self.id);
    }
}

thread_local! {
    static CURRENT_COMPLETION_TIME: Cell<Option<rune_core::time::Instant>> =
        const { Cell::new(None) };
}

/// Returns the GPU completion-handler timestamp captured for the submission whose
/// `on_submitted_work_done` callback is currently executing on this thread, if provided by the
/// backend (for example Metal's `addCompletedHandler:`).
#[doc(hidden)]
#[inline]
pub fn current_completion_timestamp() -> Option<rune_core::time::Instant> {
    CURRENT_COMPLETION_TIME.with(Cell::get)
}

/// Scoped RAII guard exposing a per-submission completion timestamp to `on_submitted_work_done`
/// callbacks on the current thread. Restores the previous value on drop or unwind.
#[cfg(any(test, all(target_vendor = "apple", feature = "metal-backend")))]
pub(crate) struct CompletionTimeScope(Option<rune_core::time::Instant>);

#[cfg(any(test, all(target_vendor = "apple", feature = "metal-backend")))]
impl CompletionTimeScope {
    #[inline]
    pub(crate) fn enter(timestamp: Option<rune_core::time::Instant>) -> Self {
        let prev = CURRENT_COMPLETION_TIME.with(|cell| cell.replace(timestamp));
        Self(prev)
    }
}

#[cfg(any(test, all(target_vendor = "apple", feature = "metal-backend")))]
impl Drop for CompletionTimeScope {
    #[inline]
    fn drop(&mut self) {
        CURRENT_COMPLETION_TIME.with(|cell| cell.set(self.0));
    }
}

/// Registers a lightweight wakeup callback fired when a committed GPU command buffer completes
/// on Rune's native Metal backend (`MTLCommandBuffer::addCompletedHandler:`).
///
/// Returns `None` on non-Metal backends (which continue polling with backoff). The callback
/// runs on Metal's internal completion thread, so it must be non-blocking, panic-free, and must
/// never re-enter `Device::poll` or acquire GPU submission locks.
#[doc(hidden)]
#[cfg_attr(
    not(all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    )),
    allow(unused_variables)
)]
pub fn register_completion_wake(
    device: &crate::Device,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Option<CompletionWakeGuard> {
    #[cfg(all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    ))]
    {
        let wakes = crate::metal::completion_wakes(device)?;
        let id = wakes.register(wake);
        Some(CompletionWakeGuard {
            wakes,
            id,
            _private: (),
        })
    }
    #[cfg(not(all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    )))]
    {
        None
    }
}

/// Attaches a one-shot wakeup callback to a still-held Metal drawable command buffer matching
/// `index` so its `addCompletedHandler:` invokes `on_complete` once `Queue::present` (or
/// `flush_held`) commits it and the GPU completes.
///
/// If the held command buffer is discarded without running its Metal completion handler,
/// `on_complete` still fires so armed counters cannot wedge. Returns `true` only when `index`
/// is currently held uncommitted on Rune's native Metal backend; returns `false` (dropping
/// `on_complete` without calling it) on all other backends or when `index` is not held.
#[doc(hidden)]
#[cfg_attr(
    not(all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    )),
    allow(unused_variables)
)]
pub fn arm_held_completion_wake(
    device: &crate::Device,
    index: crate::SubmissionIndex,
    on_complete: Box<dyn FnOnce() + Send>,
) -> bool {
    #[cfg(all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    ))]
    {
        crate::metal::arm_held_completion_wake(device, index.index, on_complete)
    }
    #[cfg(not(all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    )))]
    {
        false
    }
}

/// Waits up to `timeout` for the earliest in-flight GPU completion on Rune's native Vulkan
/// backend (blocking without holding device/queue/submit/sync locks), or falls back to a
/// non-blocking [`crate::health::poll`] on other backends.
///
/// Returns [`crate::PollStatus::WaitSucceeded`] when native Vulkan waited on a timeline semaphore
/// or fence (either retiring a completion while newer work remains in flight or hitting `timeout`),
/// signaling callers not to layer an additional sleep backoff on top.
#[doc(hidden)]
#[cfg_attr(
    not(all(
        any(target_os = "linux", target_os = "android"),
        not(feature = "test-gpu-noop")
    )),
    allow(unused_variables)
)]
pub fn poll_or_wait_completion(
    device: &crate::Device,
    timeout: std::time::Duration,
) -> Result<crate::PollStatus, crate::health::PollFailed> {
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        not(feature = "test-gpu-noop")
    ))]
    {
        crate::health::poll_using(
            || crate::health::removed(device),
            || device.wait_for_next_completion(timeout),
        )
    }
    #[cfg(not(all(
        any(target_os = "linux", target_os = "android"),
        not(feature = "test-gpu-noop")
    )))]
    {
        crate::health::poll(device, crate::PollType::Poll)
    }
}

/// Returns how many Metal command buffers on `device` attached an event-driven completion wake
/// handler. Always returns `0` on non-Metal or `test-gpu-noop` builds.
#[doc(hidden)]
#[cfg_attr(
    not(all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    )),
    allow(unused_variables)
)]
pub fn completion_wake_attached_count(device: &crate::Device) -> u64 {
    #[cfg(all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    ))]
    {
        crate::metal::completion_wakes(device).map_or(0, |wakes| wakes.attached_handler_count())
    }
    #[cfg(not(all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    )))]
    {
        0
    }
}

#[cfg(any(
    test,
    all(
        target_vendor = "apple",
        feature = "metal-backend",
        not(feature = "test-gpu-noop")
    )
))]
#[derive(Default)]
struct Inner {
    next_id: u64,
    entries: Vec<(u64, Arc<dyn Fn() + Send + Sync>)>,
}

/// Per-device registry of lightweight completion wakeup callbacks.
///
/// Lock invariant: `inner` is a strict leaf lock. Wake callbacks are cloned out into a local
/// buffer and invoked strictly after dropping `inner`, and removed entries drop outside `inner`.
#[cfg(any(test, all(target_vendor = "apple", feature = "metal-backend")))]
#[derive(Default)]
pub(crate) struct CompletionWakes {
    active: AtomicBool,
    /// Set whenever a completed-handler notification runs (including errored buffers that may skip
    /// signaling `MTLSharedEvent`); consumed by `Shared::retire`.
    dirty: AtomicBool,
    #[cfg(any(
        test,
        all(
            target_vendor = "apple",
            feature = "metal-backend",
            not(feature = "test-gpu-noop")
        )
    ))]
    attached_handlers: AtomicU64,
    #[cfg(any(
        test,
        all(
            target_vendor = "apple",
            feature = "metal-backend",
            not(feature = "test-gpu-noop")
        )
    ))]
    inner: Mutex<Inner>,
}

#[cfg(any(test, all(target_vendor = "apple", feature = "metal-backend")))]
impl CompletionWakes {
    /// Registers `wake` and returns its unique registration ID for [`Self::unregister`].
    #[cfg(any(
        test,
        all(
            target_vendor = "apple",
            feature = "metal-backend",
            not(feature = "test-gpu-noop")
        )
    ))]
    pub(crate) fn register(&self, wake: Arc<dyn Fn() + Send + Sync>) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1);
        inner.entries.push((id, wake));
        self.active.store(true, Ordering::Release);
        id
    }

    /// Removes the callback registered under `id` and drops it strictly outside the lock.
    #[cfg(any(
        test,
        all(
            target_vendor = "apple",
            feature = "metal-backend",
            not(feature = "test-gpu-noop")
        )
    ))]
    pub(crate) fn unregister(&self, id: u64) {
        let removed = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let pos = inner
                .entries
                .iter()
                .position(|(entry_id, _)| *entry_id == id);
            let removed = pos.map(|i| inner.entries.swap_remove(i));
            self.active
                .store(!inner.entries.is_empty(), Ordering::Release);
            removed
        };
        drop(removed);
    }

    /// Lock-free check indicating whether at least one wakeup listener is registered.
    #[inline]
    pub(crate) fn has_listeners(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    #[cfg(any(
        test,
        all(
            target_vendor = "apple",
            feature = "metal-backend",
            not(feature = "test-gpu-noop")
        )
    ))]
    #[inline]
    pub(crate) fn record_attached_handler(&self) {
        self.attached_handlers.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(any(
        test,
        all(
            target_vendor = "apple",
            feature = "metal-backend",
            not(feature = "test-gpu-noop")
        )
    ))]
    #[inline]
    pub(crate) fn attached_handler_count(&self) -> u64 {
        self.attached_handlers.load(Ordering::Relaxed)
    }

    /// Marks completion state dirty and notifies every registered listener outside the lock.
    ///
    /// Panics inside listeners and their destructors are caught without writing to stderr so a
    /// misbehaving callback never crosses an Objective-C completion-handler boundary.
    pub(crate) fn notify(&self) {
        self.dirty.store(true, Ordering::Release);
        #[cfg(any(
            test,
            all(
                target_vendor = "apple",
                feature = "metal-backend",
                not(feature = "test-gpu-noop")
            )
        ))]
        {
            if !self.has_listeners() {
                return;
            }
            let mut wakes: SmallBuf<Arc<dyn Fn() + Send + Sync>, 4> = SmallBuf::new();
            {
                let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                for (_, wake) in &inner.entries {
                    wakes.push(Arc::clone(wake));
                }
            }
            for wake in wakes {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    wake();
                    drop(wake);
                }))
                .ok();
            }
        }
    }

    /// Atomically returns whether a completion notification arrived since the last call and clears
    /// the flag.
    #[inline]
    pub(crate) fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn tracks_listeners_notifies_outside_lock_and_isolates_panics() {
        let wakes = Arc::new(CompletionWakes::default());
        assert!(!wakes.has_listeners());
        assert!(!wakes.take_dirty());
        assert_eq!(wakes.attached_handler_count(), 0);
        wakes.record_attached_handler();
        assert_eq!(wakes.attached_handler_count(), 1);

        let count = Arc::new(AtomicUsize::new(0));
        let saw_locked = Arc::new(AtomicBool::new(false));
        let wakes_cb = Arc::clone(&wakes);
        let count_cb = Arc::clone(&count);
        let saw_locked_cb = Arc::clone(&saw_locked);
        let id_ok = wakes.register(Arc::new(move || {
            if wakes_cb.inner.try_lock().is_err() {
                saw_locked_cb.store(true, Ordering::Relaxed);
            }
            count_cb.fetch_add(1, Ordering::Relaxed);
        }));
        let id_panic = wakes.register(Arc::new(|| panic!("simulated wake panic")));
        assert!(wakes.has_listeners());

        wakes.notify();
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert!(
            !saw_locked.load(Ordering::Relaxed),
            "wake callback must run outside CompletionWakes::inner"
        );
        assert!(wakes.take_dirty());
        assert!(!wakes.take_dirty());

        wakes.unregister(id_panic);
        assert!(wakes.has_listeners());
        wakes.unregister(id_ok);
        assert!(!wakes.has_listeners());

        // Unregistered callbacks no longer run.
        wakes.notify();
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert!(wakes.take_dirty());
    }

    #[test]
    fn unregister_drops_callback_outside_lock() {
        struct DropProbe {
            wakes: Arc<CompletionWakes>,
            dropped: Arc<AtomicBool>,
            saw_locked: Arc<AtomicBool>,
        }
        impl Drop for DropProbe {
            fn drop(&mut self) {
                if self.wakes.inner.try_lock().is_err() {
                    self.saw_locked.store(true, Ordering::Relaxed);
                }
                self.dropped.store(true, Ordering::Relaxed);
            }
        }

        let wakes = Arc::new(CompletionWakes::default());
        let dropped = Arc::new(AtomicBool::new(false));
        let saw_locked = Arc::new(AtomicBool::new(false));
        let probe = DropProbe {
            wakes: Arc::clone(&wakes),
            dropped: Arc::clone(&dropped),
            saw_locked: Arc::clone(&saw_locked),
        };
        let id = wakes.register(Arc::new(move || {
            let _keep = &probe;
        }));
        wakes.unregister(id);
        assert!(dropped.load(Ordering::Relaxed));
        assert!(
            !saw_locked.load(Ordering::Relaxed),
            "unregistered callback must drop outside CompletionWakes::inner"
        );
    }

    #[test]
    fn panicking_destructor_on_unregister_during_notify_is_caught() {
        struct PanicOnDrop {
            armed: Arc<AtomicBool>,
            dropped: Arc<AtomicBool>,
        }
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
                if self.armed.load(Ordering::Acquire) {
                    panic!("simulated wake destructor panic");
                }
            }
        }

        let wakes = Arc::new(CompletionWakes::default());
        let armed = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let slot: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
        let next_ran = Arc::new(AtomicBool::new(false));

        let wakes_cb = Arc::clone(&wakes);
        let slot_cb = Arc::clone(&slot);
        let armed_cb = Arc::clone(&armed);
        let probe = PanicOnDrop {
            armed: Arc::clone(&armed),
            dropped: Arc::clone(&dropped),
        };
        let id = wakes.register(Arc::new(move || {
            let _keep = &probe;
            if let Some(id) = slot_cb.lock().unwrap_or_else(|e| e.into_inner()).take() {
                wakes_cb.unregister(id);
                armed_cb.store(true, Ordering::Release);
            }
        }));
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(id);

        let next_ran_cb = Arc::clone(&next_ran);
        let id_next = wakes.register(Arc::new(move || {
            next_ran_cb.store(true, Ordering::Release);
        }));

        // `unregister` drops the registry's `Arc`, leaving `notify()`'s moved `Arc` as the final
        // owner; its `Drop` must run inside `catch_unwind`.
        wakes.notify();

        assert!(dropped.load(Ordering::Acquire));
        assert!(next_ran.load(Ordering::Acquire));
        assert!(wakes.take_dirty());
        wakes.unregister(id_next);
        assert!(!wakes.has_listeners());
    }

    #[test]
    fn completion_time_scope_nests_and_restores_on_unwind() {
        assert_eq!(current_completion_timestamp(), None);
        let t1 = rune_core::time::now();
        let t2 = t1 + std::time::Duration::from_millis(5);

        {
            let _outer = CompletionTimeScope::enter(Some(t1));
            assert_eq!(current_completion_timestamp(), Some(t1));
            {
                let _inner = CompletionTimeScope::enter(Some(t2));
                assert_eq!(current_completion_timestamp(), Some(t2));
            }
            assert_eq!(current_completion_timestamp(), Some(t1));
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _panic_scope = CompletionTimeScope::enter(None);
                assert_eq!(current_completion_timestamp(), None);
                panic!("simulated callback panic");
            }));
            assert!(res.is_err());
            assert_eq!(current_completion_timestamp(), Some(t1));
        }
        assert_eq!(current_completion_timestamp(), None);
    }
}

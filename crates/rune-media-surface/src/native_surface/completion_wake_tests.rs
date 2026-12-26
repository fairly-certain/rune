use super::pipeline::completion::{CompletionWorker, prepare_slot};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// Generous bound on test channels that should only ever fail on a genuine deadlock.
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

struct DeviceWitness(Arc<AtomicBool>);

impl Drop for DeviceWitness {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn event_driven_completion_wake_cuts_slow_backoff_and_ignores_idle() {
    let polls = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicBool::new(false));
    let (slow_backoff_tx, slow_backoff_rx) = mpsc::channel();
    let (poll4_tx, poll4_rx) = mpsc::channel();
    let polls_for = polls.clone();
    let completed_for = completed.clone();
    let worker = CompletionWorker::spawn_with_backoff(
        move || {
            let n = polls_for.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 4 {
                poll4_tx.send(rune_core::time::now()).ok();
            }
            if completed_for.load(Ordering::Acquire) {
                Ok(rune_gpu::PollStatus::QueueEmpty)
            } else {
                Ok(rune_gpu::PollStatus::Poll)
            }
        },
        move |wait_for| {
            if wait_for == Duration::from_millis(8) {
                slow_backoff_tx.send(()).ok();
                Duration::from_millis(500)
            } else {
                Duration::ZERO
            }
        },
    );

    let waker = worker.waker();
    // While idle, an event-driven completion wake must never trigger a spurious poll.
    waker.wake_if_active();
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(polls.load(Ordering::SeqCst), 0);

    // Advance deterministically into Slow8Ms and replace its wait with a 500 ms sleep.
    worker.wake();
    slow_backoff_rx
        .recv_timeout(WAIT_TIMEOUT)
        .expect("worker enters Slow8Ms backoff wait");
    completed.store(true, Ordering::Release);
    let signaled_at = rune_core::time::now();
    waker.wake_if_active();

    let poll4_at = poll4_rx
        .recv_timeout(WAIT_TIMEOUT)
        .expect("event-driven wake triggers 4th poll");
    let wake_latency = poll4_at.saturating_duration_since(signaled_at);
    assert!(
        wake_latency < Duration::from_millis(100),
        "expected event-driven wakeup well under the 500 ms injected backoff sleep, got {wake_latency:?}"
    );

    // Once QueueEmpty returns the worker to Idle, further completion wakes remain no-ops.
    waker.wait_idle();
    let polls_when_idle = polls.load(Ordering::SeqCst);
    assert_eq!(polls_when_idle, 4);
    waker.wake_if_active();
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(polls.load(Ordering::SeqCst), polls_when_idle);
    drop(worker);
}

#[test]
fn wake_if_active_does_not_cancel_pending_idle_retirement() {
    let released = Arc::new(AtomicBool::new(false));
    let polls = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let witness = DeviceWitness(released.clone());
    let polls_for = polls.clone();
    let worker = CompletionWorker::spawn_with(move || {
        let _ = &witness;
        let n = polls_for.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            entered_tx.send(()).ok();
            release_rx.recv().ok();
        }
        Ok(rune_gpu::PollStatus::QueueEmpty)
    });

    let waker = worker.waker();
    worker.wake();
    entered_rx
        .recv_timeout(WAIT_TIMEOUT)
        .expect("worker entered first poll");

    assert!(!worker.request_exit_when_idle());
    waker.wake_if_active();
    release_tx.send(()).ok();

    waker.wait_stopped();
    assert!(worker.is_stopped());
    drop(worker);
    assert!(
        released.load(Ordering::SeqCst),
        "worker must exit and release device after draining event-driven rewake"
    );
    assert_eq!(
        polls.load(Ordering::SeqCst),
        2,
        "event-driven rewake must run its follow-up poll before exiting"
    );
}

#[test]
fn prepare_registers_listener_before_submit_and_clears_pending_exit() {
    let slot: Mutex<Option<CompletionWorker>> = Mutex::new(None);
    let registered = Arc::new(AtomicUsize::new(0));
    let polls = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();

    // First prepare spawns and registers synchronously while leaving the worker parked in Idle.
    let reg1 = registered.clone();
    let polls1 = polls.clone();
    prepare_slot(&slot, move || {
        reg1.fetch_add(1, Ordering::SeqCst);
        CompletionWorker::spawn_with(move || {
            let n = polls1.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                entered_tx.send(()).ok();
                release_rx.recv().ok();
            }
            Ok(rune_gpu::PollStatus::QueueEmpty)
        })
    });
    assert_eq!(registered.load(Ordering::SeqCst), 1);
    assert_eq!(polls.load(Ordering::SeqCst), 0);
    assert!(
        slot.lock()
            .unwrap()
            .as_ref()
            .is_some_and(CompletionWorker::is_idle)
    );

    // Repeating prepare while idle reuses the registered worker without waking it.
    prepare_slot(&slot, || panic!("prepare must reuse an idle worker"));
    assert_eq!(registered.load(Ordering::SeqCst), 1);
    assert_eq!(polls.load(Ordering::SeqCst), 0);

    // While polling with a pending exit_when_idle, prepare clears exit_when_idle without setting
    // a spurious rewake, so the worker parks back in Idle after QueueEmpty instead of exiting.
    let waker1 = {
        let guard = slot.lock().unwrap();
        let worker = guard.as_ref().unwrap();
        worker.wake();
        worker.waker()
    };
    entered_rx
        .recv_timeout(WAIT_TIMEOUT)
        .expect("worker entered first poll");
    assert!(
        !slot
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .request_exit_when_idle()
    );
    prepare_slot(&slot, || panic!("prepare must reuse a polling worker"));
    release_tx.send(()).ok();
    waker1.wait_idle();
    assert_eq!(polls.load(Ordering::SeqCst), 1);
    assert!(
        slot.lock()
            .unwrap()
            .as_ref()
            .is_some_and(|w| !w.is_stopped() && w.is_idle())
    );

    // Once a worker has stopped, prepare replaces it and registers the new listener synchronously.
    slot.lock().unwrap().as_mut().unwrap().stop();
    assert!(
        slot.lock()
            .unwrap()
            .as_ref()
            .is_some_and(CompletionWorker::is_stopped)
    );
    let reg2 = registered.clone();
    let polls2 = polls.clone();
    prepare_slot(&slot, move || {
        reg2.fetch_add(1, Ordering::SeqCst);
        CompletionWorker::spawn_with(move || {
            polls2.fetch_add(1, Ordering::SeqCst);
            Ok(rune_gpu::PollStatus::QueueEmpty)
        })
    });
    assert_eq!(registered.load(Ordering::SeqCst), 2);
    assert_eq!(polls.load(Ordering::SeqCst), 1);
    assert!(
        slot.lock()
            .unwrap()
            .as_ref()
            .is_some_and(CompletionWorker::is_idle)
    );
    drop(slot.lock().unwrap().take());
}

#[cfg(all(target_vendor = "apple", feature = "metal-backend"))]
#[test]
fn metal_first_submission_and_restart_after_retirement_register_before_submit() {
    use super::gpu_tests::{Gpu, OFFSCREEN_FORMAT, Offscreen, draw};
    use super::pipeline::completion::{CompletionSlot, Parked};
    use super::{NativeSurface, SurfaceRenderer, synthetic};

    let Some(gpu) = Gpu::headless_wgpu() else {
        return;
    };
    // Skip cleanly when `rune-gpu/test-gpu-noop` is active (`rune-media-surface` has no
    // `test-gpu-noop` Cargo feature of its own).
    if rune_gpu::register_completion_wake(&gpu.device, Arc::new(|| {})).is_none() {
        return;
    }
    let slot = CompletionSlot::new(gpu.device.clone(), Arc::new(Parked::default()));
    assert!(!slot.is_spawned());
    slot.prepare();
    assert!(slot.is_spawned());
    assert!(
        slot.is_idle(),
        "prepare must leave the registered worker parked until submit wakes it"
    );
    drop(slot);

    let mut renderer = SurfaceRenderer::new(&gpu.device, OFFSCREEN_FORMAT);
    assert!(!renderer.completion.is_spawned());
    let surface = NativeSurface::new();
    let (done_tx, done_rx) = mpsc::channel();
    surface.set_completion_observer(Arc::new(move |t| {
        if t.completed_at.is_some() {
            done_tx.send(t.frame_id).ok();
        }
    }));

    for frame_id in [1u64, 2u64] {
        surface
            .push_bytes(synthetic(16, 16, frame_id), frame_id)
            .unwrap();
        renderer.prepare(
            &gpu.device,
            &gpu.queue,
            &[draw(&surface, [0.0, 0.0, 16.0, 16.0])],
            (16, 16),
        );
        let target = Offscreen::new(&gpu.device, 16, 16);
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&rune_gpu::RenderPassDescriptor {
                color_attachments: &[Some(rune_gpu::RenderPassColorAttachment {
                    view: &target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: rune_gpu::Operations {
                        load: rune_gpu::LoadOp::Clear(rune_gpu::Color::BLACK),
                        store: rune_gpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            renderer.draw(&mut pass, 0);
        }
        let attached_before = rune_gpu::completion_wake_attached_count(&gpu.device);
        renderer.submit(&gpu.queue, encoder);
        let attached_after = rune_gpu::completion_wake_attached_count(&gpu.device);
        assert!(
            attached_after > attached_before,
            "frame {frame_id} submit must register completion wake before Metal commits (before={attached_before}, after={attached_after})"
        );
        assert!(
            renderer.completion.is_spawned(),
            "completion worker must be spawned before submit returns on frame {frame_id}"
        );
        assert_eq!(gpu.wait(&done_rx, Duration::from_secs(10)), Some(frame_id));

        let waker = renderer.completion.waker();
        renderer.prepare(&gpu.device, &gpu.queue, &[], (16, 16));
        let empty_enc = gpu.device.create_command_encoder(&Default::default());
        renderer.submit(&gpu.queue, empty_enc);
        waker.wait_stopped();
        assert!(
            !renderer.completion.is_spawned(),
            "empty frame submit must retire completion worker after frame {frame_id}"
        );
    }
}

#[test]
fn wait_succeeded_skips_backoff_and_resets_tier_for_subsequent_poll() {
    let seen_backoff = Arc::new(Mutex::new(Vec::<Duration>::new()));
    let backoff_log = seen_backoff.clone();
    let polls = Arc::new(AtomicUsize::new(0));
    let polls_worker = polls.clone();
    let (done_tx, done_rx) = mpsc::channel();

    let worker = CompletionWorker::spawn_with_backoff(
        move || {
            let n = polls_worker.fetch_add(1, Ordering::Relaxed);
            match n {
                0 | 1 => Ok(rune_gpu::PollStatus::Poll),
                2 => Ok(rune_gpu::PollStatus::WaitSucceeded),
                3 => Ok(rune_gpu::PollStatus::Poll),
                _ => {
                    done_tx.send(n).ok();
                    Ok(rune_gpu::PollStatus::QueueEmpty)
                }
            }
        },
        move |dur| {
            backoff_log.lock().unwrap().push(dur);
            Duration::ZERO
        },
    );

    worker.wake();
    assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)), Ok(4));
    worker.waker().wait_idle();
    drop(worker);

    // First two `Poll` results step 1 ms -> 4 ms; `WaitSucceeded` skips backoff and resets the
    // tier so the fourth poll sleeps 1 ms instead of 8 ms.
    assert_eq!(
        *seen_backoff.lock().unwrap(),
        vec![
            Duration::from_millis(1),
            Duration::from_millis(4),
            Duration::from_millis(1),
        ]
    );
}

#[test]
fn armed_completion_wake_wakes_idle_worker_without_cancelling_retirement() {
    let polls = Arc::new(AtomicUsize::new(0));
    let (polled_tx, polled_rx) = mpsc::channel();
    let polls_for = polls.clone();
    let worker = CompletionWorker::spawn_with(move || {
        let n = polls_for.fetch_add(1, Ordering::SeqCst) + 1;
        polled_tx.send(n).ok();
        Ok(rune_gpu::PollStatus::QueueEmpty)
    });
    let waker = worker.waker();
    assert!(worker.is_idle());

    // Simulate an armed held drawable submission completing while the worker stayed parked in Idle.
    waker.wake_for_callback();
    assert_eq!(polled_rx.recv_timeout(WAIT_TIMEOUT), Ok(1));
    waker.wait_idle();
    assert_eq!(polls.load(Ordering::SeqCst), 1);

    // An armed wake while polling with `exit_when_idle` must still drain and exit cleanly.
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let polls2 = Arc::new(AtomicUsize::new(0));
    let polls2_for = polls2.clone();
    let worker2 = CompletionWorker::spawn_with(move || {
        let n = polls2_for.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            entered_tx.send(()).ok();
            release_rx.recv().ok();
        }
        Ok(rune_gpu::PollStatus::QueueEmpty)
    });
    let waker2 = worker2.waker();
    worker2.wake();
    entered_rx.recv_timeout(WAIT_TIMEOUT).expect("worker2 entered poll");
    assert!(!worker2.request_exit_when_idle());
    waker2.wake_for_callback();
    release_tx.send(()).ok();
    waker2.wait_stopped();
    assert_eq!(polls2.load(Ordering::SeqCst), 2);
}

#[test]
fn retire_when_idle_defers_while_armed_submission_pending_then_exits_after_drain() {
    let polls = Arc::new(AtomicUsize::new(0));
    let (polled_tx, polled_rx) = mpsc::channel();
    let polls_for = polls.clone();
    let worker = CompletionWorker::spawn_with(move || {
        let n = polls_for.fetch_add(1, Ordering::SeqCst) + 1;
        polled_tx.send(n).ok();
        Ok(rune_gpu::PollStatus::QueueEmpty)
    });
    let waker = worker.waker();
    assert!(worker.is_idle());

    // Exact race sequence: worker Idle -> arm submission -> retire_when_idle -> stays alive ->
    // armed callback fires -> worker polls & drains -> retires cleanly.
    assert!(worker.try_begin_arm());
    assert!(
        !worker.request_exit_when_idle(),
        "retire_when_idle must defer while an armed submission is pending"
    );
    std::thread::sleep(Duration::from_millis(5));
    assert!(!worker.is_stopped());
    assert_eq!(polls.load(Ordering::SeqCst), 0);

    waker.wake_for_armed();
    assert_eq!(polled_rx.recv_timeout(WAIT_TIMEOUT), Ok(1));
    waker.wait_stopped();
    assert!(worker.is_stopped());
    drop(worker);

    // Back-to-back armed submissions: first drain returns to Idle while second stays armed;
    // second drain exits cleanly.
    let polls2 = Arc::new(AtomicUsize::new(0));
    let (polled2_tx, polled2_rx) = mpsc::channel();
    let polls2_for = polls2.clone();
    let worker2 = CompletionWorker::spawn_with(move || {
        let n = polls2_for.fetch_add(1, Ordering::SeqCst) + 1;
        polled2_tx.send(n).ok();
        Ok(rune_gpu::PollStatus::QueueEmpty)
    });
    let waker2 = worker2.waker();
    assert!(worker2.try_begin_arm());
    assert!(worker2.try_begin_arm());
    assert!(!worker2.request_exit_when_idle());

    waker2.wake_for_armed();
    assert_eq!(polled2_rx.recv_timeout(WAIT_TIMEOUT), Ok(1));
    waker2.wait_idle();
    assert!(!worker2.is_stopped(), "worker must remain live until second armed wake drains");

    waker2.wake_for_armed();
    assert_eq!(polled2_rx.recv_timeout(WAIT_TIMEOUT), Ok(2));
    waker2.wait_stopped();
    assert!(worker2.is_stopped());
    drop(worker2);

    // Explicit stop() (device teardown/Drop) must still exit immediately even with armed_pending > 0.
    let mut worker3 = CompletionWorker::spawn_with(|| Ok(rune_gpu::PollStatus::QueueEmpty));
    assert!(worker3.try_begin_arm());
    worker3.stop();
    assert!(worker3.is_stopped());
}

#[test]
fn armed_completion_wake_only_wakes_and_decrements_owning_worker() {
    let worker_a = CompletionWorker::spawn_with(|| Ok(rune_gpu::PollStatus::QueueEmpty));
    let worker_b = CompletionWorker::spawn_with(|| Ok(rune_gpu::PollStatus::QueueEmpty));
    let wake_a = worker_a.waker();
    let wake_b = worker_b.waker();

    assert!(worker_a.is_idle());
    assert!(worker_b.is_idle());
    assert!(worker_a.try_begin_arm());
    assert!(worker_b.try_begin_arm());
    assert_eq!(worker_a.armed_pending(), 1);
    assert_eq!(worker_b.armed_pending(), 1);

    // Defer retirement on both workers while armed.
    assert!(!worker_a.request_exit_when_idle());
    assert!(!worker_b.request_exit_when_idle());

    // Direct per-submission completion callback wakes ONLY Worker A; Worker B stays armed and Idle.
    let on_a: Box<dyn FnOnce() + Send> = Box::new(move || wake_a.wake_for_armed());
    on_a();
    worker_a.waker().wait_stopped();
    assert_eq!(worker_a.armed_pending(), 0);
    assert!(worker_a.is_stopped());
    assert_eq!(worker_b.armed_pending(), 1);
    assert!(worker_b.is_idle());

    // Completing Worker B's submission drains and stops Worker B cleanly.
    let on_b: Box<dyn FnOnce() + Send> = Box::new(move || wake_b.wake_for_armed());
    on_b();
    worker_b.waker().wait_stopped();
    assert_eq!(worker_b.armed_pending(), 0);
    assert!(worker_b.is_stopped());
}

#[cfg(all(target_vendor = "apple", feature = "metal-backend"))]
#[test]
fn multi_worker_same_metal_device_isolates_armed_accounting() {
    use crate::native_surface::pipeline::completion::Parked;

    let instance = rune_gpu::Instance::new(rune_gpu::InstanceDescriptor::new_without_display_handle());
    let Ok(adapter) = rune_core::task::block_on(instance.request_adapter(&rune_gpu::RequestAdapterOptions {
        power_preference: rune_gpu::PowerPreference::default(),
        force_fallback_adapter: false,
        compatible_surface: None,
        apply_limit_buckets: false,
    })) else {
        return;
    };
    let Ok((device, queue)) =
        rune_core::task::block_on(adapter.request_device(&rune_gpu::DeviceDescriptor::default()))
    else {
        return;
    };

    let resolves = Arc::new(Parked::default());
    let worker_a = CompletionWorker::spawn(device.clone(), resolves.clone());
    let worker_b = CompletionWorker::spawn(device.clone(), resolves);
    assert!(worker_a.try_begin_arm());
    assert!(worker_b.try_begin_arm());

    // Also register a third idle worker on the same device that is NOT armed on anything.
    let worker_c = CompletionWorker::spawn(device.clone(), Arc::new(Parked::default()));
    assert!(!worker_a.request_exit_when_idle());
    assert!(!worker_b.request_exit_when_idle());

    // Submit a real command buffer and notify the global registry (as an unrelated submission's
    // `addCompletedHandler:` does). Neither Worker A nor Worker B may decrement `armed_pending`.
    let enc = device.create_command_encoder(&rune_gpu::CommandEncoderDescriptor::default());
    let cb = enc.finish();
    let idx = queue.submit([cb]);
    let _ = idx;
    device
        .poll(rune_gpu::PollType::wait_indefinitely())
        .expect("poll GPU completion");

    assert_eq!(
        worker_a.armed_pending(),
        1,
        "unrelated GPU completion must not decrement Worker A's armed_pending"
    );
    assert_eq!(
        worker_b.armed_pending(),
        1,
        "unrelated GPU completion must not decrement Worker B's armed_pending"
    );
    assert!(worker_a.is_idle());
    assert!(worker_b.is_idle());
    assert!(worker_c.is_idle());

    // Firing Worker A's targeted armed wake leaves Worker B untouched.
    let wa = worker_a.waker();
    wa.wake_for_armed();
    worker_a.waker().wait_stopped();
    assert_eq!(worker_a.armed_pending(), 0);
    assert_eq!(worker_b.armed_pending(), 1);
    assert!(worker_b.is_idle());

    let wb = worker_b.waker();
    wb.wake_for_armed();
    worker_b.waker().wait_stopped();
    assert_eq!(worker_b.armed_pending(), 0);
}

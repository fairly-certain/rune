use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::types::{DeviceDescriptor, InstanceFlags, PowerPreference};
use crate::vulkan::device::VulkanDeviceShared;
use crate::vulkan::vk_ffi as vk;
use crate::vulkan::{VulkanInstance, lock_unpoison};

use super::{RetainedObject, SubmitSignal, VulkanSync};

fn signal_timeline(shared: &VulkanDeviceShared, sem: vk::Semaphore, value: u64) {
    let _q = lock_unpoison(&shared.queue_lock);
    let sems = [sem];
    let vals = [value];
    let mut tl_info = vk::TimelineSemaphoreSubmitInfo {
        signal_semaphore_value_count: 1,
        p_signal_semaphore_values: vals.as_ptr(),
        ..Default::default()
    };
    let mut submit_info = vk::SubmitInfo {
        signal_semaphore_count: 1,
        p_signal_semaphores: sems.as_ptr(),
        ..Default::default()
    };
    // SAFETY: `submit_info` and `tl_info` stay live across `vkQueueSubmit`.
    unsafe { vk::push_next(&mut submit_info, &mut tl_info) };
    // SAFETY: serialized by `queue_lock`; `sem` is a live timeline semaphore on `shared`.
    unsafe {
        shared
            .raw
            .queue_submit(shared.graphics_queue, &[submit_info], vk::Fence::null())
    }
    .expect("signal timeline semaphore");
}

#[test]
fn wait_for_next_completion_reaps_pre_wait_and_post_timeout_late_callbacks() {
    let Ok(inst) = VulkanInstance::new(InstanceFlags::empty()) else {
        return;
    };
    let Ok(Some(adapter)) = inst.request_adapter(PowerPreference::None, None) else {
        return;
    };
    let Ok((device, _queue)) = adapter.open(&DeviceDescriptor::default()) else {
        return;
    };
    if !device.uses_timeline_semaphore() {
        return;
    }
    // SAFETY: `device` outlives `sync`, timeline semaphores are verified enabled, and
    // `sync.shutdown(&device.shared)` runs before return after signaling every committed serial.
    let sync = Arc::new(unsafe { VulkanSync::new(device.raw(), true) }.expect("timeline sync"));
    assert!(sync.uses_timeline_semaphore());

    // Commit and complete serial 1 on the GPU timeline semaphore.
    let (serial1, sig1) = sync.prepare_submit(&device.shared.raw).expect("prepare 1");
    assert_eq!(serial1, 1);
    let sem = match &sig1 {
        SubmitSignal::Timeline { semaphore, .. } => *semaphore,
        SubmitSignal::Fence { .. } => unreachable!(),
    };
    signal_timeline(&device.shared, sem, serial1);
    sync.commit_submit(sig1, Vec::new());
    assert!(
        sync.wait_for_serial(&device.shared, serial1, Some(Duration::from_secs(5)))
            .expect("wait serial 1")
    );
    assert_eq!(sync.last_completed_serial(), serial1);

    // 1. Causal proof of pre-wait reap:
    // Commit serial 2 without signaling it. Queue `cb1` at already-completed serial 1, and only
    // allow a background thread to signal serial 2 AFTER `cb1` runs. If pre-wait reaping were
    // removed, `wait_for_next_completion` would block until timeout before running `cb1`, so
    // `serial2` would NOT be signaled before timeout and `last_completed_serial()` would remain 1.
    let (serial2, sig2) = sync.prepare_submit(&device.shared.raw).expect("prepare 2");
    assert_eq!(serial2, 2);
    sync.commit_submit(sig2, Vec::new());

    let (cb1_tx, cb1_rx) = std::sync::mpsc::channel::<()>();
    lock_unpoison(&sync.state).retained.push(
        serial1,
        vec![RetainedObject::Callback(Box::new(move || {
            let _ = cb1_tx.send(());
        }))],
    );
    let shared_for_sig = Arc::clone(&device.shared);
    let signaler = std::thread::spawn(move || {
        if cb1_rx.recv_timeout(Duration::from_secs(2)).is_ok() {
            signal_timeline(&shared_for_sig, sem, serial2);
        }
    });
    assert!(
        sync.wait_for_next_completion(&device.shared, Duration::from_millis(250))
            .expect("wait_for_next_completion (pre-wait reap)")
    );
    signaler.join().expect("join signaler");
    assert_eq!(
        sync.last_completed_serial(),
        serial2,
        "pre-wait reap must run cb1 before blocking so serial 2 is signaled before timeout"
    );

    // 2. Proof of post-timeout reap:
    // Commit serial 3 without signaling it so the wait times out. Publish `cb2` at already-
    // completed serial 2 from a background thread while the wait is blocked, and verify `cb2` is
    // reaped on timeout while `last_completed_serial()` remains 2 (serial 3 never signaled yet).
    let (serial3, sig3) = sync.prepare_submit(&device.shared.raw).expect("prepare 3");
    assert_eq!(serial3, 3);
    sync.commit_submit(sig3, Vec::new());

    let cb2_ran = Arc::new(AtomicBool::new(false));
    let cb2_flag = Arc::clone(&cb2_ran);
    let (start_tx, start_rx) = std::sync::mpsc::channel::<()>();
    let sync_bg = Arc::clone(&sync);
    let publisher = std::thread::spawn(move || {
        start_rx.recv().expect("start");
        std::thread::sleep(Duration::from_millis(15));
        lock_unpoison(&sync_bg.state).retained.push(
            serial2,
            vec![RetainedObject::Callback(Box::new(move || {
                cb2_flag.store(true, Ordering::SeqCst);
            }))],
        );
    });
    start_tx.send(()).expect("signal start");
    let waited = sync
        .wait_for_next_completion(&device.shared, Duration::from_millis(150))
        .expect("wait_for_next_completion (post-timeout reap)");
    publisher.join().expect("join publisher");
    assert!(waited);
    assert!(
        cb2_ran.load(Ordering::SeqCst),
        "late callback published during wait behind blocked serial 3 must be reaped on timeout"
    );
    assert_eq!(sync.last_completed_serial(), serial2);

    // Signal serial 3 so `shutdown` exits immediately without waiting for timeout.
    signal_timeline(&device.shared, sem, serial3);
    assert!(sync.shutdown(&device.shared));
}

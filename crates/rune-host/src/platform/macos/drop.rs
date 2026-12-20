//! Drags from other apps onto a window, on macOS: file URLs, file promises (screenshot
//! thumbnail, Photos, browsers), bare image data, and plain text. `RuneView` implements
//! `NSDraggingDestination` natively and delegates directly to this per-view handler without any
//! runtime Obj-C subclassing.

#![allow(unsafe_code)]

#[doc(hidden)] pub mod ops;
#[doc(hidden)] pub mod staging;

use std::cell::{Cell, RefCell};
use std::collections::hash_map::Entry;
#[cfg(any(test, feature = "test-hooks"))]
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

#[cfg(any(test, feature = "test-hooks"))]
use rune_objc::app_kit::NSPasteboardItem;
use rune_objc::app_kit::{NSPasteboard, NSView};
use rune_objc::foundation::{NSArray, NSDictionary, NSError, NSOperationQueue, NSThread, NSURL};
#[cfg(any(test, feature = "test-hooks"))]
use rune_objc::{Class, Imp, Sel, msg_send_super, register_once, sel};
use rune_objc::{
    AnyObject, NSPoint, NSString, RcBlock, Retained, autoreleasepool, class, lookup_class, msg_send,
};
use rune_core::fx::FxHashMap;
use winit::platform::macos::{MacosDragDestination, WindowExtMacOS};

use crate::window::FileStep;

#[doc(hidden)] pub use ops::{
    DestState, DragFeedbackOps, DropMeta, NS_DRAG_OP_COPY, NS_DRAG_OP_GENERIC, NS_DRAG_OP_LINK,
    NS_DRAG_OP_MOVE, NS_DRAG_OP_NONE, can_prepare_drop, can_prepare_drop_with_mask,
    can_prepare_drop_with_mask_and_mods, drag_operation_from_ns_op, drag_operations_from_ns_mask,
    mods_from_cocoa_flags, ns_drag_operation_from_feedback,
    ns_drag_operation_from_feedback_with_mods, operation, resolve_ns_operation,
    resolve_ns_operation_with_mods,
};
#[doc(hidden)] pub use staging::file_path;
#[cfg(any(test, feature = "test-hooks"))]
use staging::{
    FILE_URL, PLAIN_TEXT, PROMISED_NAME, PROMISED_TYPE, StagedImage, UTF8_TEXT, extension,
    free_name, is_ephemeral_drop_path, url_stem, write_staged_image_with,
};
use staging::{
    Item, PendingDrop, StagedEntry, drop_dir, drop_step_with, expected_promise_files,
    has_text_item, items, materialize_entries, plain_file_paths, registered_types,
    spawn_image_drop_with_meta, stage_file_item, stage_image, stage_promise_fallback,
    text_from_pasteboard,
};

#[doc(hidden)] pub struct Dest {
    /// Identifies one window's registration so a late promise from a closed window cannot land in
    /// a later window allocated at the same content view address.
    #[doc(hidden)] pub token: u64,
    #[doc(hidden)] pub state: DestState,
}

thread_local! {
    /// Each content view's steps since its host last took them, by the view's address (a trusted
    /// internal pointer key, so Fx-hashed).
    #[doc(hidden)] pub static DESTS: RefCell<FxHashMap<usize, Dest>> = RefCell::default();
    static NEXT_TOKEN: Cell<u64> = const { Cell::new(1) };
}

/// Removes a window's content view from `DESTS` when the window goes, so a later window whose
/// view reuses the same address inherits no queued drag steps or hover state.
#[doc(hidden)] pub struct DropTarget {
    #[doc(hidden)] pub key: usize,
    #[doc(hidden)] pub token: u64,
}

impl Drop for DropTarget {
    fn drop(&mut self) {
        DESTS.try_with(|d| {
            // One probe: remove only this registration's entry, not a later window's at the same address.
            if let Entry::Occupied(dest) = d.borrow_mut().entry(self.key) && dest.get().token == self.token { dest.remove(); }
        }).ok();
    }
}

#[doc(hidden)] pub fn register(key: usize) -> DropTarget {
    let token = NEXT_TOKEN.with(|n| {
        let next = n.get();
        n.set(next.wrapping_add(1).max(1));
        next
    });
    DESTS.with(|d| {
        d.borrow_mut().insert(key, Dest { token, state: DestState::default() });
    });
    DropTarget { key, token }
}

fn with_dest_mut(key: usize, token: Option<u64>, f: impl FnOnce(&mut Dest)) {
    DESTS.with(|d| {
        let mut map = d.borrow_mut();
        if let Some(dest) = map.get_mut(&key).filter(|dest| token.is_none_or(|t| dest.token == t)) {
            f(dest);
        }
    });
}

struct MacDropDestination {
    #[doc(hidden)] pub key: usize,
}

impl MacosDragDestination for MacDropDestination {
    fn dragging_entered(&self, view: &NSView, info: &AnyObject) -> usize {
        contained(0, || {
            // SAFETY: AppKit invokes `-draggingEntered:` on the main thread with live `NSView` and
            // `NSDraggingInfo`.
            unsafe { update(self.key, view, info) }
        })
    }

    fn dragging_updated(&self, view: &NSView, info: &AnyObject) -> usize {
        contained(0, || {
            // SAFETY: AppKit invokes `-draggingUpdated:` on the main thread with live `NSView` and
            // `NSDraggingInfo`.
            unsafe { update(self.key, view, info) }
        })
    }

    fn dragging_exited(&self, _view: &NSView, _info: Option<&AnyObject>) {
        contained((), || if over(self.key) { push(self.key, FileStep::Leave); });
    }

    fn prepare_for_drag_operation(&self, view: &NSView, info: &AnyObject) -> bool {
        contained(false, || {
            // SAFETY: AppKit invokes `-prepareForDragOperation:` on the main thread with live
            // `NSView` and `NSDraggingInfo`.
            let (mask, at, mods) = unsafe {
                let mask: usize = msg_send![info, draggingSourceOperationMask];
                (mask, location(view, info), current_mods())
            };
            let (is_over, feedback_ops) = drag_feedback_state_for(self.key, at, mods);
            can_prepare_drop_with_mask_and_mods(is_over, mask, feedback_ops, mods)
        })
    }

    fn perform_drag_operation(&self, view: &NSView, info: &AnyObject) -> bool {
        contained(false, || {
            // SAFETY: AppKit invokes `-performDragOperation:` on the main thread with live `NSView`
            // and `NSDraggingInfo`.
            unsafe { perform_drop(self.key, view, info) }
        })
    }
}

/// The content view of `window` takes drags of files, file promises and image data. The
/// returned guard removes the view's entry from `DESTS` when the window goes.
#[doc(hidden)] pub fn install(window: &winit::window::Window) -> Option<DropTarget> {
    let view = super::geometry::rune_content_view(window)?;
    let key = Retained::as_ptr(&view) as usize;
    let type_strings: Vec<String> = registered_types().into_iter().map(|s| s.to_string_utf8()).collect();
    let type_refs: Vec<&str> = type_strings.iter().map(String::as_str).collect();
    let handler: Rc<dyn MacosDragDestination> = Rc::new(MacDropDestination { key });
    if !window.set_drag_destination(&type_refs, Some(handler)) {
        return None;
    }
    Some(register(key))
}

/// The steps of drags over `window` since the last call.
#[doc(hidden)] pub fn take(window: &winit::window::Window) -> Vec<FileStep> {
    super::geometry::rune_content_view(window).map_or_else(Vec::new, |v| take_key(Retained::as_ptr(&v) as usize))
}

#[doc(hidden)] pub fn take_key(key: usize) -> Vec<FileStep> {
    DESTS.with(|d| d.borrow_mut().get_mut(&key).map(|d| std::mem::take(&mut d.state.steps)).unwrap_or_default())
}

/// Syncs the runtime's hovered `DropFeedback` for any active drag (files, promises, images, or
/// plain text) on `window`.
#[doc(hidden)] pub fn set_feedback(window: &winit::window::Window, feedback: Option<&crate::el::DropFeedback>) {
    let Some(view) = super::geometry::rune_content_view(window) else { return };
    set_feedback_key(Retained::as_ptr(&view) as usize, feedback);
}

#[doc(hidden)] pub fn set_feedback_key(key: usize, feedback: Option<&crate::el::DropFeedback>) {
    if feedback.is_none() { return; }
    with_dest_mut(key, None, |dest| dest.state.set_feedback(feedback));
}

#[doc(hidden)] pub fn push(key: usize, step: FileStep) {
    with_dest_mut(key, None, |dest| dest.state.push_into(step));
}

#[doc(hidden)] pub fn push_for(key: usize, token: u64, step: FileStep) {
    with_dest_mut(key, Some(token), |dest| dest.state.push_into(step));
}

#[doc(hidden)] pub fn push_drop_for(key: usize, token: u64, drag_id: u64, step: FileStep) {
    with_dest_mut(key, Some(token), |dest| dest.state.push_completed_drop(drag_id, step));
}

#[doc(hidden)] pub fn current_drag_id(key: usize) -> u64 {
    DESTS.with(|d| d.borrow().get(&key).map_or(0, |d| d.state.drag_id))
}

#[doc(hidden)] pub fn token(key: usize) -> Option<u64> { DESTS.with(|d| d.borrow().get(&key).map(|d| d.token)) }

#[doc(hidden)] pub fn drag_state(key: usize) -> (bool, bool, Option<bool>) {
    DESTS.with(|d| d.borrow().get(&key).map_or((false, false, None), |d| d.state.drag_state()))
}

#[doc(hidden)] pub fn drag_feedback_state(key: usize) -> (bool, Option<DragFeedbackOps>) {
    DESTS.with(|d| d.borrow().get(&key).map_or((false, None), |d| (d.state.over, d.state.feedback_ops)))
}

#[doc(hidden)] pub fn drag_feedback_state_for(
    key: usize,
    at: (f32, f32),
    mods: crate::Mods,
) -> (bool, Option<DragFeedbackOps>) {
    DESTS.with(|d| {
        d.borrow()
            .get(&key)
            .map_or((false, None), |d| (d.state.over, d.state.effective_feedback(at, mods)))
    })
}

#[doc(hidden)] pub fn over(key: usize) -> bool { drag_feedback_state(key).0 }

#[doc(hidden)] pub fn clear_over(key: usize) {
    with_dest_mut(key, None, |dest| dest.state.clear_over());
}

/// A promise drop's `NSFilePromiseReceiver`s, kept until the drop lands and then released on the
/// main thread rather than on the operation queue's worker.
#[doc(hidden)] pub struct Receivers {
    #[doc(hidden)] pub _held: Vec<Retained<AnyObject>>,
}

// SAFETY: retain counts are atomic, and `Drop` hops onto the main queue whenever `Receivers`
// drops off the main thread so AppKit `NSFilePromiseReceiver`s never deallocate off main.
unsafe impl Send for Receivers {}

impl Drop for Receivers {
    fn drop(&mut self) {
        if !self._held.is_empty() && !NSThread::is_main_thread() {
            struct MainDrop(Vec<Retained<AnyObject>>);
            // SAFETY: moved exclusively onto the main dispatch queue to be dropped on the main thread.
            unsafe impl Send for MainDrop {}
            impl MainDrop { fn release(self) { drop(self.0); } }
            let held = MainDrop(std::mem::take(&mut self._held));
            crate::platform::main_queue::on_main(move || held.release());
        }
    }
}

/// Delivers a completed background drop onto the main dispatch queue, waking winit's run loop so
/// `Host::flush_files` drains it on the next turn, and releases the drop's receivers there.
fn deliver_on_main(
    key: usize, token: u64, drag_id: u64, paths: Vec<PathBuf>, at: (f32, f32), meta: DropMeta,
    keep: &Mutex<Option<Receivers>>,
) {
    let receivers = keep.lock().unwrap_or_else(|e| e.into_inner()).take();
    let step = drop_step_with(paths, at, meta);
    crate::platform::main_queue::on_main(move || {
        push_drop_for(key, token, drag_id, step);
        drop(receivers);
    });
}

fn finish_pending(
    key: usize, token: u64, drag_id: u64, at: (f32, f32), meta: DropMeta,
    pending: &Mutex<PendingDrop>, keep: &Mutex<Option<Receivers>>,
    step: impl FnOnce(&mut PendingDrop) -> Option<Vec<PathBuf>>,
) {
    let done = step(&mut pending.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some(paths) = done { deliver_on_main(key, token, drag_id, paths, at, meta, keep); }
}

fn spawn_image_drop(
    key: usize, token: u64, drag_id: u64, entries: Vec<StagedEntry>, at: (f32, f32), meta: DropMeta,
) -> bool {
    spawn_image_drop_with_meta(entries, at, meta, move |step| {
        crate::platform::main_queue::on_main(move || push_drop_for(key, token, drag_id, step));
    })
}

/// Live modifier flags read from `+[NSEvent modifierFlags]` on the AppKit main thread.
unsafe fn current_mods() -> crate::Mods {
    // SAFETY: AppKit invokes drag destination callbacks on the main thread;
    // `+[NSEvent modifierFlags]` returns `NSUInteger`.
    let raw_flags: usize = unsafe { msg_send![class!(NSEvent), modifierFlags] };
    mods_from_cocoa_flags(raw_flags as u64)
}

/// The drag's position in `view`, in points from its top-left.
unsafe fn location(view: &NSView, info: &AnyObject) -> (f32, f32) {
    // SAFETY: `info` is a live `NSDraggingInfo` from AppKit on the main thread; `-draggingLocation` returns `NSPoint`.
    let p: NSPoint = unsafe { msg_send![info, draggingLocation] };
    let p = view.convert_point_from_view(p, None);
    let y = if view.is_flipped() { p.y } else { view.bounds().size.height - p.y };
    (p.x as f32, y as f32)
}

#[doc(hidden)] pub unsafe fn pasteboard(info: &AnyObject) -> Retained<NSPasteboard> {
    // SAFETY: `info` is a live `NSDraggingInfo` from AppKit on the main thread;
    // `-draggingPasteboard` returns a non-null `+0` `NSPasteboard *`.
    let raw: *mut NSPasteboard = unsafe { msg_send![info, draggingPasteboard] };
    // SAFETY: Retains the returned `NSPasteboard`.
    unsafe { Retained::retain_raw(raw) }.expect("NSDraggingInfo.draggingPasteboard returned null")
}

/// A drag entered or moved: `EnterWith` / `EnterTextWith` when it starts to be taken, then
/// `MoveWith`. Runtime `DropFeedback` governs the returned `NSDragOperation` for both files and
/// plain text when fresh for `(at, mods)`; stale feedback or entry falls back to the
/// modifier-aware source-mask resolver so AppKit never prematurely rejects a move-only, link-only,
/// or newly moved drag before runtime evaluation.
unsafe fn update(key: usize, view: &NSView, info: &AnyObject) -> usize {
    autoreleasepool(|| {
        // SAFETY: called on the main thread from AppKit drag destination callbacks; `view` is a live
        // `NSView`, `info` is a live `NSDraggingInfo`, and the selectors match `NSDraggingInfo`.
        unsafe {
            let mask: usize = msg_send![info, draggingSourceOperationMask];
            let allowed = drag_operations_from_ns_mask(mask);
            let (mods, at) = (current_mods(), location(view, info));
            let (is_over, feedback_ops) = drag_feedback_state_for(key, at, mods);
            if allowed.is_empty() {
                if is_over { push(key, FileStep::Leave); }
                return NS_DRAG_OP_NONE;
            }
            if is_over {
                let op = resolve_ns_operation_with_mods(mask, feedback_ops, mods);
                push(key, FileStep::MoveWith { at, mods, allowed, operation: None });
                return op;
            }
            let pb = pasteboard(info);
            let paths: Vec<PathBuf> = items(&pb).iter().map(|(_, item)| item.hover_path()).collect();
            if !paths.is_empty() {
                push(key, FileStep::EnterWith { paths, at, mods, allowed, operation: None });
                return resolve_ns_operation_with_mods(mask, None, mods);
            }
            if has_text_item(&pb) {
                push(key, FileStep::EnterTextWith { at, mods, allowed, operation: None });
                return resolve_ns_operation_with_mods(mask, None, mods);
            }
            NS_DRAG_OP_NONE
        }
    })
}

/// Runs an AppKit drag callback's body. A panic answers `refused` instead of unwinding into
/// AppKit, which would abort the app.
#[doc(hidden)] pub fn contained<T>(refused: T, body: impl FnOnce() -> T) -> T {
    contained_named("drop callback", refused, body)
}

fn contained_named<T>(what: &str, refused: T, body: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).unwrap_or_else(|_| {
        eprintln!("rune: {what} panicked");
        refused
    })
}

#[doc(hidden)] pub fn make_promise_reader(
    key: usize, token: u64, at: (f32, f32), pending_files: Arc<Mutex<PendingDrop>>,
    keep_files: Arc<Mutex<Option<Receivers>>>,
    extract: impl Fn(*mut NSURL, *mut NSError) -> Option<PathBuf> + 'static,
) -> RcBlock<dyn Fn(*mut NSURL, *mut NSError)> {
    make_promise_reader_with_meta(key, token, 0, at, DropMeta::default(), pending_files, keep_files, extract)
}

#[doc(hidden)] pub fn make_promise_reader_with_meta(
    key: usize, token: u64, drag_id: u64, at: (f32, f32), meta: DropMeta,
    pending_files: Arc<Mutex<PendingDrop>>, keep_files: Arc<Mutex<Option<Receivers>>>,
    extract: impl Fn(*mut NSURL, *mut NSError) -> Option<PathBuf> + 'static,
) -> RcBlock<dyn Fn(*mut NSURL, *mut NSError)> {
    let extract: Box<dyn Fn(*mut NSURL, *mut NSError) -> Option<PathBuf>> = Box::new(extract);
    RcBlock::new(move |url: *mut NSURL, error: *mut NSError| {
        contained_named("file promise reader", (), || {
            let path = extract(url, error);
            finish_pending(key, token, drag_id, at, meta, &pending_files, &keep_files, |p| p.finish_promise(path));
        });
    })
}

/// The drop: files at once, image data copied synchronously from the live pasteboard and written
/// off the UI thread, and file promises once their sources have written them, all in one
/// `FileStep::DropWith` (or `DropTextWith` for plain text) carrying the drop-time modifiers and
/// allowed mask. `operation` is always `None` so Rune's runtime evaluates the live target's
/// `DropFeedback` at the drop point instead of trusting a stale or default AppKit operation.
unsafe fn perform_drop(key: usize, view: &NSView, info: &AnyObject) -> bool {
    autoreleasepool(|| {
        // SAFETY: AppKit invokes `-performDragOperation:` on the main thread with a live
        // `NSView` and a live `NSDraggingInfo`.
        unsafe {
            let drag_id = current_drag_id(key);
            let at = location(view, info);
            let mods = current_mods();
            let (is_over, feedback_ops) = drag_feedback_state_for(key, at, mods);
            let mask: usize = msg_send![info, draggingSourceOperationMask];
            let resolved_op = resolve_ns_operation_with_mods(mask, feedback_ops, mods);
            if !can_prepare_drop_with_mask_and_mods(is_over, mask, feedback_ops, mods) || resolved_op == NS_DRAG_OP_NONE {
                push(key, FileStep::Leave);
                return false;
            }
            let meta = DropMeta {
                mods,
                allowed: drag_operations_from_ns_mask(mask),
                operation: None,
            };
            let pb = pasteboard(info);
            let items = items(&pb);
            let mut entries = Vec::with_capacity(items.len());
            let mut produced = Vec::with_capacity(items.len());
            let (mut has_staged, mut promised) = (false, false);
            for (item, found) in &items {
                let entry = match found {
                    Item::File(path) => stage_file_item(item, path),
                    Item::Image(kind, ext) => stage_image(item, kind, ext).map(StagedEntry::Image),
                    Item::Promise(_) => {
                        promised = true;
                        None
                    }
                };
                produced.push(entry.is_some());
                if let Some(entry) = entry {
                    has_staged |= entry.needs_background_write();
                    entries.push(entry);
                }
            }
            if promised && let Some(tok) = token(key) {
                match receive(key, tok, drag_id, &pb, entries, has_staged, at, meta) {
                    Ok(()) => { clear_over(key); return true; }
                    Err(returned) => {
                        let mut kept = returned.into_iter();
                        let mut rebuilt = Vec::with_capacity(items.len());
                        has_staged = false;
                        for ((item, found), had_entry) in items.iter().zip(produced) {
                            let entry = if had_entry {
                                kept.next()
                            } else if matches!(found, Item::Promise(_)) {
                                stage_promise_fallback(item)
                            } else {
                                None
                            };
                            if let Some(entry) = entry {
                                has_staged |= entry.needs_background_write();
                                rebuilt.push(entry);
                            }
                        }
                        entries = rebuilt;
                    }
                }
            }
            if has_staged {
                let fallback_files = plain_file_paths(&entries);
                if let Some(tok) = token(key) && spawn_image_drop(key, tok, drag_id, entries, at, meta) {
                    clear_over(key);
                    return true;
                }
                if !fallback_files.is_empty() {
                    push(key, FileStep::DropWith {
                        paths: fallback_files, at, mods: meta.mods, allowed: meta.allowed, operation: meta.operation,
                    });
                    return true;
                }
                push(key, FileStep::Leave);
                return false;
            }
            let paths = plain_file_paths(&entries);
            if paths.is_empty() {
                if let Some(text) = text_from_pasteboard(&pb) {
                    push(key, FileStep::DropTextWith {
                        text, at, mods: meta.mods, allowed: meta.allowed, operation: meta.operation,
                    });
                    return true;
                }
                push(key, FileStep::Leave);
                return false;
            }
            push(key, FileStep::DropWith {
                paths, at, mods: meta.mods, allowed: meta.allowed, operation: meta.operation,
            });
            true
        }
    })
}

/// Asks each promise's source to write its files into a temporary folder and, when staged images
/// are also present, offloads their transcoding and disk writes onto a background thread. Once
/// every asynchronous task finishes, all paths drop together at `at` with `meta`.
#[doc(hidden)] pub unsafe fn receive(
    key: usize, token: u64, drag_id: u64, pb: &NSPasteboard, entries: Vec<StagedEntry>,
    has_staged: bool, at: (f32, f32), meta: DropMeta,
) -> Result<(), Vec<StagedEntry>> {
    // SAFETY: called on the main thread with a live `NSPasteboard`; Objective-C selectors match
    // `NSPasteboard`/`NSFilePromiseReceiver`/`NSOperationQueue`, `keep` retains every receiver
    // until the drop lands (where AppKit passes a live `NSURL` when `error` is null), and
    // `deliver_on_main` hops back to the main queue before touching thread-local state.
    unsafe {
        let Some(class) = lookup_class(c"NSFilePromiseReceiver") else { return Err(entries) };
        let classes = NSArray::from_ptrs(&[std::ptr::from_ref(class).cast::<AnyObject>()]);
        let opts = NSDictionary::new();
        let raw_receivers: *mut NSArray = msg_send![pb, readObjectsForClasses: classes.as_ptr(), options: opts.as_ptr()];
        let Some(receivers) = Retained::retain_raw(raw_receivers) else { return Err(entries) };
        let receivers = receivers.to_vec();
        if receivers.is_empty() { return Err(entries); }
        let Some(dir) = drop_dir() else { return Err(entries) };
        // The sources write off the main thread; staged images run on their own worker; the drop
        // is queued back on the main queue once every piece has finished, and not before every
        // receiver has been asked (a fast source can answer while the next is still being asked).
        let queue = NSOperationQueue::new();
        let leading = if has_staged { Vec::new() } else { plain_file_paths(&entries) };
        let pending = Arc::new(Mutex::new(PendingDrop::registering(leading)));
        pending.lock().unwrap_or_else(|e| e.into_inner()).add_expected(usize::from(has_staged));
        // The receivers live until the drop lands, and go on the main thread.
        let keep = Arc::new(Mutex::new(Some(Receivers { _held: receivers.clone() })));
        let destination = NSURL::file_url_with_path_is_directory(&NSString::from_str(&dir.to_string_lossy()), true);
        for receiver in &receivers {
            let reader = make_promise_reader_with_meta(
                key, token, drag_id, at, meta, pending.clone(), keep.clone(),
                |url, error| {
                    error
                        .is_null()
                        .then(|| url.as_ref()?.path())
                        .flatten()
                        .map(|p| PathBuf::from(p.to_string_utf8()))
                },
            );
            let _: () = msg_send![receiver, receivePromisedFilesAtDestination: destination.as_ptr(), options: opts.as_ptr(),
                operationQueue: queue.as_ptr(), reader: reader.as_ptr()];
            // `fileNames` is populated once `receivePromisedFilesAtDestination:` is called and
            // matches the actual promised files even when `fileTypes` advertises multiple UTIs.
            let types_raw: *mut NSArray = msg_send![receiver, fileTypes];
            let names_raw: *mut NSArray = msg_send![receiver, fileNames];
            let types_count = Retained::retain_raw(types_raw).map_or(0, |t| t.count());
            let names_count = Retained::retain_raw(names_raw).map_or(0, |n| n.count());
            let files = expected_promise_files(names_count, types_count);
            pending.lock().unwrap_or_else(|e| e.into_inner()).add_expected(files);
        }
        if has_staged {
            let fallback_files = plain_file_paths(&entries);
            let (pending_imgs, keep_imgs) = (pending.clone(), keep.clone());
            let spawned = std::thread::Builder::new().name("rune-drop-write".into()).spawn(move || {
                let leading = materialize_entries(entries);
                finish_pending(key, token, drag_id, at, meta, &pending_imgs, &keep_imgs, |p| p.finish_leading(leading));
            });
            if spawned.is_err() {
                finish_pending(key, token, drag_id, at, meta, &pending, &keep, |p| p.finish_leading(fallback_files));
            }
        }
        finish_pending(key, token, drag_id, at, meta, &pending, &keep, PendingDrop::finish_registering);
        Ok(())
    }
}

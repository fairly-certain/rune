//! Pure macOS drag-and-drop operation resolution, modifier-flag translation, and per-window
//! feedback/step state. Kept free of AppKit and Objective-C so every rule runs headless on Linux
//! and macOS alike.

use rune_transfer::drag_out::{DragOperation, DragOperations};

use crate::el::DropFeedback;
use crate::window::FileStep;

/// AppKit `NSDragOperation` bit values (`NSDragging.h`).
#[doc(hidden)] pub const NS_DRAG_OP_NONE: usize = 0;
#[doc(hidden)] pub const NS_DRAG_OP_COPY: usize = 1;
#[doc(hidden)] pub const NS_DRAG_OP_LINK: usize = 2;
#[doc(hidden)] pub const NS_DRAG_OP_GENERIC: usize = 4;
#[doc(hidden)] pub const NS_DRAG_OP_MOVE: usize = 16;

/// AppKit `NSEventModifierFlags` bits (`NSEvent.h`).
const NS_EVENT_MOD_SHIFT: u64 = 1 << 17;
const NS_EVENT_MOD_CONTROL: u64 = 1 << 18;
const NS_EVENT_MOD_OPTION: u64 = 1 << 19;
const NS_EVENT_MOD_COMMAND: u64 = 1 << 20;

/// Metadata captured from AppKit for a single drag step or committed drop so async image and
/// file-promise deliveries keep the modifiers, allowed mask, and operation seen at drop time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[doc(hidden)] pub struct DropMeta {
    #[doc(hidden)] pub mods: crate::Mods,
    #[doc(hidden)] pub allowed: DragOperations,
    #[doc(hidden)] pub operation: Option<DragOperation>,
}

/// Cached acceptance and preferred operation extracted from the runtime's [`DropFeedback`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[doc(hidden)] pub struct DragFeedbackOps {
    #[doc(hidden)] pub accepted: DragOperations,
    #[doc(hidden)] pub preferred: Option<DragOperation>,
}

impl DragFeedbackOps {
    #[doc(hidden)] pub fn from_feedback(feedback: &DropFeedback) -> Self {
        Self {
            accepted: feedback.accepted_operations(),
            preferred: feedback.operation(),
        }
    }

    #[doc(hidden)] pub const fn is_refused(self) -> bool {
        self.accepted.is_empty()
    }

    #[doc(hidden)] pub fn resolve_ns_operation(self, source_mask: usize) -> usize {
        self.resolve_ns_operation_with_mods(source_mask, crate::Mods::default())
    }

    #[doc(hidden)] pub fn resolve_ns_operation_with_mods(
        self,
        source_mask: usize,
        mods: crate::Mods,
    ) -> usize {
        let fb = DropFeedback::new(self.preferred).accepts(self.accepted);
        ns_drag_operation_from_feedback_with_mods(source_mask, &fb, mods)
    }
}

/// Per-view drag state shared by the AppKit drop target and cross-platform unit tests.
#[derive(Debug, Default)]
#[doc(hidden)] pub struct DestState {
    #[doc(hidden)] pub steps: Vec<FileStep>,
    /// A drag this view takes is over it.
    #[doc(hidden)] pub over: bool,
    /// Active drag carries plain text only.
    #[doc(hidden)] pub over_text: bool,
    /// Latest runtime `DropFeedback` acceptance/operation for any active drag (files, promises,
    /// images, or plain text).
    #[doc(hidden)] pub feedback_ops: Option<DragFeedbackOps>,
    /// Monotonic identifier incremented on every `Enter*` so a late async drop cannot clear a
    /// newer drag in the same window.
    #[doc(hidden)] pub drag_id: u64,
    /// Incremented on every `Enter*` and whenever `at` or `mods` changes on `Move*`.
    #[doc(hidden)] pub hover_gen: u64,
    /// `hover_gen` when runtime `DropFeedback` was last recorded for the active drag.
    #[doc(hidden)] pub feedback_gen: Option<u64>,
    /// Last pointer position observed on an active drag.
    #[doc(hidden)] pub last_at: Option<(f32, f32)>,
    /// Last modifier flags observed on an active drag.
    #[doc(hidden)] pub last_mods: crate::Mods,
}

impl DestState {
    /// Applies runtime `DropFeedback` when a drag is active over the view. `None` leaves the
    /// prior state untouched so an un-evaluated hover frame never falsely refuses a drag.
    #[doc(hidden)] pub fn set_feedback(&mut self, feedback: Option<&DropFeedback>) {
        let Some(fb) = feedback else { return };
        if self.over {
            self.feedback_ops = Some(DragFeedbackOps::from_feedback(fb));
            self.feedback_gen = Some(self.hover_gen);
        }
    }

    /// Whether the cached feedback matches the latest entered/moved position and modifiers.
    #[doc(hidden)] pub fn has_fresh_feedback(&self) -> bool {
        self.feedback_gen == Some(self.hover_gen)
    }

    /// Returns cached feedback only when it was freshly evaluated for `(at, mods)`; otherwise
    /// returns `None` so commit-time AppKit checks never falsely reject a drop using stale
    /// feedback from an earlier hover position or modifier state.
    #[doc(hidden)] pub fn effective_feedback(&self, at: (f32, f32), mods: crate::Mods) -> Option<DragFeedbackOps> {
        if self.has_fresh_feedback() && self.last_at == Some(at) && self.last_mods == mods {
            self.feedback_ops
        } else {
            None
        }
    }

    fn begin_drag(&mut self, over_text: bool, at: Option<(f32, f32)>, mods: crate::Mods) {
        self.drag_id = self.drag_id.wrapping_add(1).max(1);
        self.hover_gen = self.hover_gen.wrapping_add(1).max(1);
        self.over = true;
        self.over_text = over_text;
        self.feedback_ops = None;
        self.feedback_gen = None;
        self.last_at = at;
        self.last_mods = mods;
    }

    fn record_move(&mut self, at: (f32, f32), mods: crate::Mods) {
        if self.last_at != Some(at) || self.last_mods != mods {
            self.hover_gen = self.hover_gen.wrapping_add(1).max(1);
            self.last_at = Some(at);
            self.last_mods = mods;
        }
        self.over = true;
    }

    /// Appends `step`, coalescing consecutive `Move`/`MoveWith` steps and updating drag/feedback
    /// state on enter, leave, and drop transitions.
    #[doc(hidden)] pub fn push_into(&mut self, step: FileStep) {
        // A move replaces the move before it: the host wants only the latest position.
        if matches!(step, FileStep::Move(_) | FileStep::MoveWith { .. })
            && matches!(self.steps.last(), Some(FileStep::Move(_) | FileStep::MoveWith { .. }))
        {
            self.steps.pop();
        }
        match &step {
            FileStep::Enter(_, at) => self.begin_drag(false, *at, crate::Mods::default()),
            FileStep::EnterWith { at, mods, .. }
            | FileStep::EnterFilesAndTextWith { at, mods, .. } => {
                self.begin_drag(false, Some(*at), *mods);
            }
            FileStep::EnterTextWith { at, mods, .. } => {
                self.begin_drag(true, Some(*at), *mods);
            }
            FileStep::Move(at) => self.record_move(*at, crate::Mods::default()),
            FileStep::MoveWith { at, mods, .. } => self.record_move(*at, *mods),
            FileStep::Drop(..)
            | FileStep::DropWith { .. }
            | FileStep::DropDetachedWith { .. }
            | FileStep::DropTextWith { .. }
            | FileStep::DropFilesAndTextWith { .. }
            | FileStep::Leave => {
                self.clear_over();
            }
        }
        self.steps.push(step);
    }

    /// Delivers a completed async drop for `drag_id`. Clears active hover state only when no
    /// newer drag has entered the window since the drop started. When a newer drag is active,
    /// drops stale `Leave` failures completely and converts completed drops into
    /// `FileStep::DropDetachedWith` so runtime dispatch leaves the newer drag's hover untouched.
    #[doc(hidden)] pub fn push_completed_drop(&mut self, drag_id: u64, step: FileStep) {
        if self.drag_id == drag_id {
            self.clear_over();
            self.steps.push(step);
            return;
        }
        match step {
            FileStep::Leave => {}
            FileStep::DropWith { paths, at, mods, allowed, operation } => {
                self.steps.push(FileStep::DropDetachedWith { paths, at, mods, allowed, operation });
            }
            FileStep::DropDetachedWith { .. } => {
                self.steps.push(step);
            }
            FileStep::Drop(paths, Some(at)) => {
                self.steps.push(FileStep::DropDetachedWith {
                    paths,
                    at,
                    mods: crate::Mods::default(),
                    allowed: DragOperations::COPY,
                    operation: None,
                });
            }
            _ => {}
        }
    }

    #[doc(hidden)] pub fn clear_over(&mut self) {
        (self.over, self.over_text, self.feedback_ops, self.feedback_gen) = (false, false, None, None);
        self.last_at = None;
        self.last_mods = crate::Mods::default();
    }

    #[doc(hidden)] pub fn drag_state(&self) -> (bool, bool, Option<bool>) {
        (self.over, self.over_text, self.feedback_ops.map(|ops| !ops.is_refused()))
    }

    #[doc(hidden)] pub fn can_prepare_drop(&self) -> bool {
        can_prepare_drop(self.over, self.feedback_ops)
    }

    #[doc(hidden)] pub fn resolve_ns_operation(&self, source_mask: usize) -> usize {
        resolve_ns_operation(source_mask, self.feedback_ops)
    }

    #[doc(hidden)] pub fn resolve_ns_operation_with_mods(
        &self,
        source_mask: usize,
        mods: crate::Mods,
    ) -> usize {
        resolve_ns_operation_with_mods(source_mask, self.feedback_ops, mods)
    }
}

/// Maps raw Cocoa `NSEventModifierFlags` bits into Rune's macOS [`crate::Mods`].
/// Command maps to both `cmd` and `logo`; Control maps to `ctrl` only. Non-modifier bits such as
/// CapsLock, NumericPad, Help, and Function are ignored.
#[doc(hidden)] pub const fn mods_from_cocoa_flags(raw_flags: u64) -> crate::Mods {
    let shift = raw_flags & NS_EVENT_MOD_SHIFT != 0;
    let ctrl = raw_flags & NS_EVENT_MOD_CONTROL != 0;
    let alt = raw_flags & NS_EVENT_MOD_OPTION != 0;
    let logo = raw_flags & NS_EVENT_MOD_COMMAND != 0;
    crate::Mods { shift, cmd: logo, alt, ctrl, logo }
}

/// Converts an AppKit `NSDragOperation` source mask into [`DragOperations`].
#[doc(hidden)] pub fn drag_operations_from_ns_mask(mask: usize) -> DragOperations {
    let mut ops = DragOperations::NONE;
    if mask & (NS_DRAG_OP_COPY | NS_DRAG_OP_GENERIC) != 0 {
        ops |= DragOperations::COPY;
    }
    if mask & NS_DRAG_OP_MOVE != 0 {
        ops |= DragOperations::MOVE;
    }
    if mask & NS_DRAG_OP_LINK != 0 {
        ops |= DragOperations::LINK;
    }
    ops
}

/// Converts a single AppKit `NSDragOperation` value into [`DragOperation`].
#[doc(hidden)] pub const fn drag_operation_from_ns_op(op: usize) -> Option<DragOperation> {
    match op {
        NS_DRAG_OP_COPY | NS_DRAG_OP_GENERIC => Some(DragOperation::Copy),
        NS_DRAG_OP_MOVE => Some(DragOperation::Move),
        NS_DRAG_OP_LINK => Some(DragOperation::Link),
        _ => None,
    }
}

/// The default operation a drag gets before runtime feedback arrives: copy, else what the source
/// calls generic, else none (a Rune window's own drag-out offers nothing to the app).
#[doc(hidden)] pub const fn operation(mask: usize) -> usize {
    if mask & NS_DRAG_OP_COPY != 0 {
        NS_DRAG_OP_COPY
    } else if mask & NS_DRAG_OP_GENERIC != 0 {
        NS_DRAG_OP_GENERIC
    } else {
        NS_DRAG_OP_NONE
    }
}

const fn single_ns_op(source_mask: usize, op: DragOperation) -> usize {
    match op {
        DragOperation::Copy => operation(source_mask),
        DragOperation::Move => {
            if source_mask & NS_DRAG_OP_MOVE != 0 { NS_DRAG_OP_MOVE } else { NS_DRAG_OP_NONE }
        }
        DragOperation::Link => {
            if source_mask & NS_DRAG_OP_LINK != 0 { NS_DRAG_OP_LINK } else { NS_DRAG_OP_NONE }
        }
        _ => NS_DRAG_OP_NONE,
    }
}

/// Resolves the `NSDragOperation` to return to AppKit from `source_mask` and runtime `feedback`
/// with default (empty) modifier flags.
#[doc(hidden)] pub fn ns_drag_operation_from_feedback(
    source_mask: usize,
    feedback: &DropFeedback,
) -> usize {
    ns_drag_operation_from_feedback_with_mods(source_mask, feedback, crate::Mods::default())
}

/// Resolves the `NSDragOperation` to return to AppKit from `source_mask`, runtime `feedback`, and
/// live modifier flags `mods`. An explicit preferred operation wins when accepted and offered by
/// the source; otherwise the intersection is resolved with Rune's modifier precedence.
#[doc(hidden)] pub fn ns_drag_operation_from_feedback_with_mods(
    source_mask: usize,
    feedback: &DropFeedback,
    mods: crate::Mods,
) -> usize {
    let accepted = feedback.accepted_operations();
    if accepted.is_empty() {
        return NS_DRAG_OP_NONE;
    }
    if let Some(preferred) = feedback.operation().filter(|op| accepted.contains(*op)) {
        let op = single_ns_op(source_mask, preferred);
        if op != NS_DRAG_OP_NONE {
            return op;
        }
    }
    let intersected = drag_operations_from_ns_mask(source_mask) & accepted;
    if let Some(resolved) = intersected.resolve(mods) {
        return single_ns_op(source_mask, resolved);
    }
    NS_DRAG_OP_NONE
}

/// Resolves the `NSDragOperation` for an active drag with default modifiers: uses `feedback` when
/// available, otherwise falls back to the copy-first default [`operation`].
#[doc(hidden)] pub fn resolve_ns_operation(
    source_mask: usize,
    feedback: Option<DragFeedbackOps>,
) -> usize {
    resolve_ns_operation_with_mods(source_mask, feedback, crate::Mods::default())
}

/// Resolves the `NSDragOperation` for an active drag using live modifier flags `mods`.
/// When `feedback` is `None` (unevaluated or stale at commit time), resolves the source mask
/// with `mods` so move-only and link-only drags are allowed to reach runtime evaluation.
#[doc(hidden)] pub fn resolve_ns_operation_with_mods(
    source_mask: usize,
    feedback: Option<DragFeedbackOps>,
    mods: crate::Mods,
) -> usize {
    match feedback {
        Some(ops) => ops.resolve_ns_operation_with_mods(source_mask, mods),
        None => drag_operations_from_ns_mask(source_mask)
            .resolve(mods)
            .map_or(NS_DRAG_OP_NONE, |op| single_ns_op(source_mask, op)),
    }
}

/// Whether `prepareForDragOperation:` should allow the drop to proceed (independent of mask).
#[doc(hidden)] pub fn can_prepare_drop(is_over: bool, feedback: Option<DragFeedbackOps>) -> bool {
    is_over && !feedback.is_some_and(DragFeedbackOps::is_refused)
}

/// Whether `prepareForDragOperation:` should allow the drop to proceed against `source_mask`
/// with default modifiers.
#[doc(hidden)] pub fn can_prepare_drop_with_mask(
    is_over: bool,
    source_mask: usize,
    feedback: Option<DragFeedbackOps>,
) -> bool {
    can_prepare_drop_with_mask_and_mods(is_over, source_mask, feedback, crate::Mods::default())
}

/// Whether `prepareForDragOperation:` should allow the drop to proceed against `source_mask`
/// and live modifier flags `mods`.
#[doc(hidden)] pub fn can_prepare_drop_with_mask_and_mods(
    is_over: bool,
    source_mask: usize,
    feedback: Option<DragFeedbackOps>,
    mods: crate::Mods,
) -> bool {
    is_over && resolve_ns_operation_with_mods(source_mask, feedback, mods) != NS_DRAG_OP_NONE
}

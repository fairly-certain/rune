//! Zero-cost-when-unset post-dispatch pointer and scroll observability (`App::on_window_pointer`).

use std::rc::Rc;

pub use rune_present::timing::stage::{
    PointerHandled, SharedWindowPointer, WindowPointerEvent, WindowPointerKind,
};

use super::super::touch_machine::TOUCH_SLOP;
use super::CLICK_SLOP;
use super::*;

#[derive(Clone, Copy)]
struct DownCandidate {
    pos: [f32; 2],
    handled: PointerHandled,
    touch_id: Option<u64>,
    primary: bool,
}

/// Per-runtime post-dispatch pointer observability hook and click-synthesis state.
///
/// Stored behind `Option<Box<_>>` on `HostState` so windows without `on_window_pointer` pay only
/// a single pointer-width `Option` check and zero allocations or clock reads.
#[doc(hidden)]
pub struct PointerObservability {
    hook: SharedWindowPointer,
    last_down: Option<DownCandidate>,
}

#[inline]
const fn merge_handled(a: PointerHandled, b: PointerHandled) -> PointerHandled {
    match (a, b) {
        (PointerHandled::Handler, _) | (_, PointerHandled::Handler) => PointerHandled::Handler,
        (PointerHandled::BuiltIn, _) | (_, PointerHandled::BuiltIn) => PointerHandled::BuiltIn,
        _ => PointerHandled::None,
    }
}

#[inline]
fn classify_action(action: &Action) -> (PointerHandled, bool, Option<&str>) {
    match action {
        Action::Press(p, ..)
        | Action::DoublePress(p, ..)
        | Action::ModifiedPress(p, ..)
        | Action::Link(p, ..) => (PointerHandled::Handler, true, Some(p.as_str())),
        Action::MiddlePress(p, ..)
        | Action::SecondaryPress(p, ..)
        | Action::LinkSecondary(p, ..) => (PointerHandled::Handler, false, Some(p.as_str())),
        Action::PointerMove(p, _)
        | Action::Drag(p, ..)
        | Action::DragRepeat(p, ..)
        | Action::DragStart(p)
        | Action::DragEnd(p, _)
        | Action::LongPress(p, _)
        | Action::LongPressDrag(p, _)
        | Action::EdgeDrag(p, _) => (PointerHandled::Handler, false, Some(p.as_str())),
        Action::GestureArena(ev) => (PointerHandled::Handler, false, Some(ev.path.as_str())),
        Action::AppDrag(..) => (PointerHandled::Handler, false, None),
        // Queued wheel actions can be declined by `on_wheel` handlers; classify them after dispatch.
        Action::Gesture(_, gesture)
            if !matches!(
                gesture,
                crate::runtime::gesture_dispatch::Gesture::TouchWheel(_)
            ) =>
        {
            (PointerHandled::Handler, false, None)
        }
        Action::FocusControl(p)
        | Action::Focus(p, ..)
        | Action::FieldMenu(p, ..)
        | Action::Dismiss(p)
        | Action::A11y(p, _) => (PointerHandled::BuiltIn, false, Some(p.as_str())),
        Action::SelectionChange(p, _)
        | Action::ScrimWheelDismiss(p) => (PointerHandled::BuiltIn, false, Some(p.as_str())),
        Action::HandleDrag(..)
        | Action::TextDrag(..)
        | Action::PrimaryRepost(_)
        | Action::SecondaryRepost { .. }
        | Action::WheelRepost(..) => (PointerHandled::BuiltIn, false, None),
        _ => (PointerHandled::None, false, None),
    }
}

#[inline]
fn emit_hook(hook: &SharedWindowPointer, event: &WindowPointerEvent) {
    if let Ok(mut cb) = hook.try_borrow_mut() {
        cb(event);
    }
}

#[inline]
fn classify_queue_since<'a>(
    queue: &'a ActionQueue,
    q_start: usize,
    coalesced_start: u64,
    mut resolve_path: impl FnMut(&str) -> Option<usize>,
) -> (PointerHandled, bool, Option<usize>) {
    let mut handled = PointerHandled::None;
    let mut queued_click = false;
    let mut target_idx = None;
    let mut apply = |action: &'a Action| {
        let (h, is_click, path) = classify_action(action);
        let promotes = matches!(
            (handled, h),
            (
                PointerHandled::None,
                PointerHandled::BuiltIn | PointerHandled::Handler
            ) | (PointerHandled::BuiltIn, PointerHandled::Handler)
        );
        handled = merge_handled(handled, h);
        queued_click |= is_click;
        if (is_click || promotes || target_idx.is_none())
            && let Some(p) = path
            && let Some(idx) = resolve_path(p)
        {
            target_idx = Some(idx);
        }
    };
    // If an unpressed mouse `PointerMove` coalesced into the pre-existing tail entry
    // (`q_start - 1`), classify it FIRST to preserve original dispatch order ahead of any
    // newly queued child actions at `q_start..`.
    if let Some(prev) = q_start.checked_sub(1)
        && let Some(entry) = queue.entry_at(prev)
        && entry.coalesced_gen != coalesced_start
        && entry.coalesced_gen.wrapping_sub(coalesced_start) < (u64::MAX / 2)
        && matches!(entry.action, Action::PointerMove(..))
    {
        apply(&entry.action);
    }
    for action in queue.iter().skip(q_start) {
        apply(action);
    }
    (handled, queued_click, target_idx)
}

impl RuntimeCore {
    /// Installs or clears the post-dispatch pointer observability hook for this runtime.
    #[inline]
    #[doc(hidden)]
    pub fn set_window_pointer_hook(&mut self, hook: Option<SharedWindowPointer>) {
        self.host.pointer_obs = hook.map(|hook| {
            Box::new(PointerObservability {
                hook,
                last_down: None,
            })
        });
    }

    /// Returns whether a post-dispatch pointer observability hook is currently installed.
    #[inline]
    #[doc(hidden)]
    pub fn has_window_pointer_hook(&self) -> bool {
        self.host.pointer_obs.is_some()
    }

    /// Clears any pending click candidate when a pointer gesture is cancelled externally.
    #[inline]
    #[doc(hidden)]
    pub fn clear_observed_pointer_down(&mut self) {
        if let Some(obs) = self.host.pointer_obs.as_deref_mut() {
            obs.last_down = None;
        }
    }

    /// Emits a single post-dispatch event for a known node (used when raw `on_touch` claims a contact).
    #[inline]
    #[doc(hidden)]
    pub fn emit_observed_pointer_node(
        &self,
        kind: WindowPointerKind,
        x: f32,
        y: f32,
        node_idx: Option<usize>,
        handled: PointerHandled,
    ) {
        let Some(obs) = self.host.pointer_obs.as_deref() else {
            return;
        };
        let hook = Rc::clone(&obs.hook);
        let event = self.build_pointer_event(kind, x, y, node_idx, handled);
        emit_hook(&hook, &event);
    }

    #[inline]
    #[doc(hidden)]
    pub fn scroll_obs_fingerprint(&self) -> Option<(usize, u64)> {
        self.host
            .pointer_obs
            .is_some()
            .then(|| self.scroll_fingerprint())
    }

    #[inline]
    #[doc(hidden)]
    pub fn emit_observed_scroll(
        &mut self,
        x: f32,
        y: f32,
        target_idx: Option<usize>,
        handled: PointerHandled,
    ) {
        if self.host.pointer_obs.is_none() {
            return;
        }
        self.emit_observed_scroll_slow(x, y, target_idx, handled);
    }

    #[cold]
    #[inline(never)]
    fn emit_observed_scroll_slow(
        &mut self,
        x: f32,
        y: f32,
        target_idx: Option<usize>,
        handled: PointerHandled,
    ) {
        let Some(mut obs) = self.host.pointer_obs.take() else {
            return;
        };
        if handled.is_handled() {
            obs.last_down = None;
        }
        let target_idx = target_idx.or_else(|| self.top_hit(x, y));
        let event = self.build_pointer_event(WindowPointerKind::Scroll, x, y, target_idx, handled);
        let hook = Rc::clone(&obs.hook);
        self.host.pointer_obs = Some(obs);
        emit_hook(&hook, &event);
    }

    #[inline]
    fn selection_obs_active(&self) -> bool {
        self.edit.selectable.phase.selection().is_some()
            || self.edit.input_click.dragging_path().is_some()
    }

    fn scroll_fingerprint(&self) -> (usize, u64) {
        let hash = self.scroll.scrolls.iter().fold(0u64, |acc, (id, st)| {
            acc ^ id.0.rotate_left(17)
                ^ st.offset.to_bits()
                ^ st.x.offset.to_bits().rotate_left(7)
                ^ u64::from(st.slack.height().to_bits()).rotate_left(13)
                ^ u64::from(st.glide().map_or(0, f32::to_bits)).rotate_left(29)
        });
        (self.scroll.scrolls.len(), hash)
    }

    fn classify_queued_actions(
        &self,
        q_start: usize,
        coalesced_start: u64,
    ) -> (PointerHandled, bool, Option<usize>) {
        classify_queue_since(&self.frame.queue, q_start, coalesced_start, |p| {
            self.live_index(p)
        })
    }

    fn node_down_handled(&self, i: usize, x: f32, y: f32, primary: bool) -> PointerHandled {
        let Some(n) = self.tree.get_node(i) else {
            return PointerHandled::None;
        };
        if !self.node_disabled(i) {
            let h = &n.handlers;
            let explicit = if primary {
                (!self.node_press_disabled(i) && h.on_press.is_some())
                    || h.on_double_press.is_some()
                    || h.on_drag.is_some()
                    || h.drag_out.is_some()
                    || h.app_drag.is_some()
                    || self.link_at(i, x, y).is_some()
            } else {
                h.on_secondary_press.is_some()
            };
            if explicit {
                return PointerHandled::Handler;
            }
        }
        if primary && (self.textbox_input(i).is_some() || self.is_selectable(i)) {
            return PointerHandled::BuiltIn;
        }
        PointerHandled::None
    }

    fn build_pointer_event(
        &self,
        kind: WindowPointerKind,
        x: f32,
        y: f32,
        node_idx: Option<usize>,
        handled: PointerHandled,
    ) -> WindowPointerEvent {
        let k = self.zoom();
        let (node_id, role, trace_name, disabled) =
            match node_idx.and_then(|i| self.tree.get_node(i).map(|n| (i, n))) {
                Some((i, n)) => (Some(n.id.0), n.role(), n.trace_name, self.node_disabled(i)),
                None => (None, "", None, false),
            };
        WindowPointerEvent::new(
            rune_core::time::now(),
            crate::input::time::current(),
            self.window_key_rc(),
            kind,
            [x * k, y * k],
            node_id,
            role,
            trace_name,
            disabled,
            handled,
        )
    }

    #[inline]
    #[doc(hidden)]
    pub fn observe_pointer_down<R>(
        &mut self,
        x: f32,
        y: f32,
        primary: bool,
        touch_id: Option<u64>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        if self.host.pointer_obs.is_none() {
            return f(self);
        }
        let mut f = Some(f);
        let mut out = None;
        self.observe_pointer_down_slow(x, y, primary, touch_id, &mut |rt| {
            if let Some(func) = f.take() {
                out = Some(func(rt));
            }
        });
        let Some(out) = out else {
            unreachable!("observe_pointer_down_slow invokes closure once");
        };
        out
    }

    #[cold]
    #[inline(never)]
    fn observe_pointer_down_slow(
        &mut self,
        x: f32,
        y: f32,
        primary: bool,
        touch_id: Option<u64>,
        f: &mut dyn FnMut(&mut Self),
    ) {
        let Some(mut obs) = self.host.pointer_obs.take() else {
            f(self);
            return;
        };
        let pre_hit = self.top_hit(x, y);
        let q_start = self.frame.queue.len();
        let coalesced_start = self.frame.queue.coalesced_moves();
        let prev_sel = self.selection_obs_active();
        let prev_arena = self.pointer.gesture_arena.has_mouse_contact();
        let was_touch_active = touch_id.is_some() && self.pointer.touching();
        f(self);
        let (mut handled, _, action_target) = self.classify_queued_actions(q_start, coalesced_start);
        let held_idx = if primary {
            self.pointer
                .press
                .held()
                .and_then(|h| self.live_index(&h.path))
        } else {
            None
        };
        let target_idx = action_target.or(held_idx).or(pre_hit);
        if let Some(i) = target_idx {
            handled = merge_handled(handled, self.node_down_handled(i, x, y, primary));
        }
        if (!prev_sel && self.selection_obs_active())
            || self.pointer.autoscroll_active()
            || self.pointer.scroll_drag.is_active()
        {
            handled = merge_handled(handled, PointerHandled::BuiltIn);
        }
        if !prev_arena && self.pointer.gesture_arena.has_mouse_contact() {
            handled = merge_handled(handled, PointerHandled::Handler);
        }
        let dismissed = self
            .frame
            .queue
            .iter()
            .skip(q_start)
            .any(|a| matches!(a, Action::Dismiss(..)));
        if primary {
            let multi_touch = touch_id.is_some_and(|id| {
                was_touch_active
                    || obs
                        .last_down
                        .is_some_and(|d| d.touch_id.is_some_and(|prev| prev != id))
            });
            obs.last_down = (!dismissed && !multi_touch).then_some(DownCandidate {
                pos: [x, y],
                handled,
                touch_id,
                primary: true,
            });
        }
        let event = self.build_pointer_event(WindowPointerKind::Down, x, y, target_idx, handled);
        let hook = Rc::clone(&obs.hook);
        self.host.pointer_obs = Some(obs);
        emit_hook(&hook, &event);
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    #[doc(hidden)]
    pub fn observe_pointer_up<R>(
        &mut self,
        x: f32,
        y: f32,
        primary: bool,
        touch_id: Option<u64>,
        cancelled: bool,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        if self.host.pointer_obs.is_none() {
            return f(self);
        }
        let mut f = Some(f);
        let mut out = None;
        self.observe_pointer_up_slow(x, y, primary, touch_id, cancelled, &mut |rt| {
            if let Some(func) = f.take() {
                out = Some(func(rt));
            }
        });
        let Some(out) = out else {
            unreachable!("observe_pointer_up_slow invokes closure once");
        };
        out
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn observe_pointer_up_slow(
        &mut self,
        x: f32,
        y: f32,
        primary: bool,
        touch_id: Option<u64>,
        cancelled: bool,
        f: &mut dyn FnMut(&mut Self),
    ) {
        let Some(mut obs) = self.host.pointer_obs.take() else {
            f(self);
            return;
        };
        let pre_hit = self.top_hit(x, y);
        let q_start = self.frame.queue.len();
        let coalesced_start = self.frame.queue.coalesced_moves();
        let was_pan = self.touch_pan_active();
        let was_scroll_drag = self.pointer.scroll_drag.is_active();
        let was_selected_by_drag = self.selected_by_drag();
        let was_autoscroll = self.pointer.autoscroll_active();
        let held_snap = self.pointer.press.held().map(|h| {
            (
                self.live_index(&h.path),
                h.inside(),
                h.moved,
                matches!(h.hit, capture::Hit::Cancelled),
                h.button == crate::PointerButton::Primary,
            )
        });
        f(self);
        let (mut handled, queued_click, action_target) = self.classify_queued_actions(q_start, coalesced_start);
        if was_pan || was_scroll_drag || was_selected_by_drag || was_autoscroll {
            handled = merge_handled(handled, PointerHandled::BuiltIn);
        }
        let held_idx = held_snap.and_then(|(idx, inside, _, _, is_prim)| {
            (primary && is_prim && inside).then_some(idx).flatten()
        });
        let target_idx = action_target.or(held_idx).or(pre_hit);
        let touch = touch_id.is_some();
        let still_touching = touch && self.pointer.touching();
        let down = if primary {
            let candidate = obs.last_down.take();
            if cancelled || still_touching {
                None
            } else {
                candidate.filter(|d| d.primary && d.touch_id == touch_id)
            }
        } else {
            None
        };
        let up_event = self.build_pointer_event(WindowPointerKind::Up, x, y, target_idx, handled);
        let click_event = if primary && !cancelled {
            let click_from_down = down.is_some_and(|d| {
                let slop = if touch { TOUCH_SLOP } else { CLICK_SLOP };
                let (dx, dy) = ((x - d.pos[0]).abs(), (y - d.pos[1]).abs());
                let within = if touch {
                    dx * dx + dy * dy <= slop * slop
                } else {
                    dx <= slop && dy <= slop
                };
                let (had_held, had_inside, had_moved, had_cancelled) =
                    held_snap.map_or((false, false, false, false), |(_, i, m, c, p)| (p, i, m, c));
                within
                    && !had_moved
                    && !had_cancelled
                    && !was_pan
                    && !was_scroll_drag
                    && !was_selected_by_drag
                    && (had_inside || !had_held)
            });
            (queued_click || click_from_down).then(|| {
                let click_handled =
                    merge_handled(handled, down.map_or(PointerHandled::None, |d| d.handled));
                self.build_pointer_event(WindowPointerKind::Click, x, y, target_idx, click_handled)
            })
        } else {
            None
        };
        let hook = Rc::clone(&obs.hook);
        self.host.pointer_obs = Some(obs);
        emit_hook(&hook, &up_event);
        if let Some(click) = click_event {
            emit_hook(&hook, &click);
        }
    }

    #[inline]
    #[doc(hidden)]
    pub fn observe_pointer_move<R>(&mut self, x: f32, y: f32, f: impl FnOnce(&mut Self) -> R) -> R {
        if self.host.pointer_obs.is_none() {
            return f(self);
        }
        let mut f = Some(f);
        let mut out = None;
        self.observe_pointer_move_slow(x, y, &mut |rt| {
            if let Some(func) = f.take() {
                out = Some(func(rt));
            }
        });
        let Some(out) = out else {
            unreachable!("observe_pointer_move_slow invokes closure once");
        };
        out
    }

    #[cold]
    #[inline(never)]
    fn observe_pointer_move_slow(&mut self, x: f32, y: f32, f: &mut dyn FnMut(&mut Self)) {
        let Some(obs) = self.host.pointer_obs.take() else {
            f(self);
            return;
        };
        let q_start = self.frame.queue.len();
        let coalesced_start = self.frame.queue.coalesced_moves();
        let prev_sel = self.selection_obs_active();
        f(self);
        let (mut handled, _, action_target) = self.classify_queued_actions(q_start, coalesced_start);
        if self.pointer.scroll_drag.is_active()
            || self.pointer.autoscroll_active()
            || self.edit.input_click.dragging_path().is_some()
            || (!prev_sel && self.selection_obs_active())
        {
            handled = merge_handled(handled, PointerHandled::BuiltIn);
        }
        let target_idx = action_target.or_else(|| self.top_hit(x, y));
        let event = self.build_pointer_event(WindowPointerKind::Move, x, y, target_idx, handled);
        let hook = Rc::clone(&obs.hook);
        self.host.pointer_obs = Some(obs);
        emit_hook(&hook, &event);
    }

    #[inline]
    #[doc(hidden)]
    pub fn observe_pointer_touch_move<R>(
        &mut self,
        x: f32,
        y: f32,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        if self.host.pointer_obs.is_none() {
            return f(self);
        }
        let mut f = Some(f);
        let mut out = None;
        self.observe_pointer_touch_move_slow(x, y, &mut |rt| {
            if let Some(func) = f.take() {
                out = Some(func(rt));
            }
        });
        let Some(out) = out else {
            unreachable!("observe_pointer_touch_move_slow invokes closure once");
        };
        out
    }

    #[cold]
    #[inline(never)]
    fn observe_pointer_touch_move_slow(&mut self, x: f32, y: f32, f: &mut dyn FnMut(&mut Self)) {
        let Some(mut obs) = self.host.pointer_obs.take() else {
            f(self);
            return;
        };
        let q_start = self.frame.queue.len();
        let coalesced_start = self.frame.queue.coalesced_moves();
        let scroll_fp = self.scroll_fingerprint();
        let was_pan = self.touch_pan_active();
        let prev_sel = self.selection_obs_active();
        f(self);
        let (mut handled, _, action_target) = self.classify_queued_actions(q_start, coalesced_start);
        let panned = was_pan || self.touch_pan_active() || self.scroll_fingerprint() != scroll_fp;
        let kind = if panned {
            obs.last_down = None;
            handled = merge_handled(handled, PointerHandled::BuiltIn);
            WindowPointerKind::Scroll
        } else {
            if self.edit.input_click.dragging_path().is_some()
                || (!prev_sel && self.selection_obs_active())
            {
                handled = merge_handled(handled, PointerHandled::BuiltIn);
            }
            WindowPointerKind::Move
        };
        let target_idx = action_target.or_else(|| self.top_hit(x, y));
        let event = self.build_pointer_event(kind, x, y, target_idx, handled);
        let hook = Rc::clone(&obs.hook);
        self.host.pointer_obs = Some(obs);
        emit_hook(&hook, &event);
    }

    #[inline]
    #[doc(hidden)]
    pub fn observe_pointer_scroll<R>(
        &mut self,
        x: f32,
        y: f32,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        if self.host.pointer_obs.is_none() {
            return f(self);
        }
        let mut f = Some(f);
        let mut out = None;
        self.observe_pointer_scroll_slow(x, y, &mut |rt| {
            if let Some(func) = f.take() {
                out = Some(func(rt));
            }
        });
        let Some(out) = out else {
            unreachable!("observe_pointer_scroll_slow invokes closure once");
        };
        out
    }

    #[cold]
    #[inline(never)]
    fn observe_pointer_scroll_slow(&mut self, x: f32, y: f32, f: &mut dyn FnMut(&mut Self)) {
        let Some(mut obs) = self.host.pointer_obs.take() else {
            f(self);
            return;
        };
        let q_start = self.frame.queue.len();
        let coalesced_start = self.frame.queue.coalesced_moves();
        let scroll_fp = self.scroll_fingerprint();
        f(self);
        let deferred_wheel = self.frame.queue.iter().skip(q_start).any(|a| {
            matches!(
                a,
                Action::Wheel(..)
                    | Action::Gesture(_, crate::runtime::gesture_dispatch::Gesture::TouchWheel(_))
            )
        });
        if deferred_wheel {
            self.host.pointer_obs = Some(obs);
            return;
        }
        let (mut handled, _, action_target) = self.classify_queued_actions(q_start, coalesced_start);
        if self.scroll_fingerprint() != scroll_fp {
            handled = merge_handled(handled, PointerHandled::BuiltIn);
        }
        if handled.is_handled() {
            obs.last_down = None;
        }
        let target_idx = action_target.or_else(|| self.top_hit(x, y));
        let event = self.build_pointer_event(WindowPointerKind::Scroll, x, y, target_idx, handled);
        let hook = Rc::clone(&obs.hook);
        self.host.pointer_obs = Some(obs);
        emit_hook(&hook, &event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse_move(x: f32, y: f32) -> PointerEvent {
        let mut ev = PointerEvent::default();
        ev.x = x;
        ev.y = y;
        ev.window_x = x;
        ev.window_y = y;
        ev.telemetry.kind = crate::PointerKind::Mouse;
        ev
    }

    #[test]
    fn coalesced_pointer_move_stays_observable_and_reports_queue_change() {
        let mut q = ActionQueue::default();
        let resolve = |p: &str| match p {
            "panel" => Some(7),
            "other" => Some(9),
            _ => None,
        };

        // First move queues 1 entry and reports Handler on panel.
        let q1 = q.len();
        let c1 = q.coalesced_moves();
        q.push(Action::PointerMove("panel".into(), mouse_move(1.0, 2.0)));
        assert!(q.len() != q1 || q.coalesced_moves() != c1);
        assert_eq!(
            classify_queue_since(&q, q1, c1, resolve),
            (PointerHandled::Handler, false, Some(7))
        );

        // Second unpressed mouse move on same path coalesces (len stays 1), yet both
        // `observe.rs` classification and `cursor.rs` change check see the handled move.
        let q2 = q.len();
        let c2 = q.coalesced_moves();
        q.push(Action::PointerMove("panel".into(), mouse_move(4.0, 5.0)));
        assert_eq!(q.len(), 1);
        assert!(q.len() != q2 || q.coalesced_moves() != c2);
        assert_eq!(
            classify_queue_since(&q, q2, c2, resolve),
            (PointerHandled::Handler, false, Some(7))
        );

        // A coalesced move followed by a BuiltIn action still promotes to Handler on panel.
        let q3 = q.len();
        let c3 = q.coalesced_moves();
        q.push(Action::PointerMove("panel".into(), mouse_move(6.0, 7.0)));
        q.push(Action::FocusControl("other".into()));
        assert_eq!(
            classify_queue_since(&q, q3, c3, resolve),
            (PointerHandled::Handler, false, Some(7))
        );

        // When nothing was queued or coalesced, a pre-existing tail move is not re-reported.
        let q4 = q.len();
        let c4 = q.coalesced_moves();
        q.push(Action::PointerMove("panel".into(), mouse_move(8.0, 9.0)));
        let q5 = q.len();
        let c5 = q.coalesced_moves();
        assert_eq!(
            classify_queue_since(&q, q5, c5, resolve),
            (PointerHandled::None, false, None)
        );
        assert_eq!(
            classify_queue_since(&q, q4, c4, resolve),
            (PointerHandled::Handler, false, Some(7))
        );

        // A coalesced parent move followed by a newly queued child move must preserve dispatch
        // order and report the parent (first handler), not the child.
        let mut nested = ActionQueue::default();
        let resolve_nested = |p: &str| match p {
            "parent" => Some(11),
            "child" => Some(22),
            _ => None,
        };
        nested.push(Action::PointerMove("parent".into(), mouse_move(1.0, 1.0)));
        let qn = nested.len();
        let cn = nested.coalesced_moves();
        nested.push(Action::PointerMove("parent".into(), mouse_move(2.0, 2.0)));
        nested.push(Action::PointerMove("child".into(), mouse_move(2.0, 2.0)));
        assert_eq!(nested.len(), 2);
        assert_eq!(
            classify_queue_since(&nested, qn, cn, resolve_nested),
            (PointerHandled::Handler, false, Some(11))
        );
    }
}

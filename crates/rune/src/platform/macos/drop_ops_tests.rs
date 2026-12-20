use super::*;
use std::path::PathBuf;

use rune_transfer::drag_out::{DragOperation, DragOperations};

const NS_EVENT_MOD_SHIFT: u64 = 1 << 17;
const NS_EVENT_MOD_CONTROL: u64 = 1 << 18;
const NS_EVENT_MOD_OPTION: u64 = 1 << 19;
const NS_EVENT_MOD_COMMAND: u64 = 1 << 20;

#[test]
fn mods_from_cocoa_flags_maps_only_shift_ctrl_alt_and_cmd() {
    assert_eq!(mods_from_cocoa_flags(0), crate::Mods::NONE);
    assert_eq!(mods_from_cocoa_flags(NS_EVENT_MOD_SHIFT), crate::Mods::SHIFT);
    assert_eq!(
        mods_from_cocoa_flags(NS_EVENT_MOD_CONTROL),
        crate::Mods { ctrl: true, ..crate::Mods::NONE },
    );
    assert_eq!(mods_from_cocoa_flags(NS_EVENT_MOD_OPTION), crate::Mods::ALT);
    assert_eq!(
        mods_from_cocoa_flags(NS_EVENT_MOD_COMMAND),
        crate::Mods { cmd: true, logo: true, ..crate::Mods::NONE },
    );
    assert_eq!(
        mods_from_cocoa_flags(
            NS_EVENT_MOD_SHIFT | NS_EVENT_MOD_CONTROL | NS_EVENT_MOD_OPTION | NS_EVENT_MOD_COMMAND
        ),
        crate::Mods { shift: true, cmd: true, alt: true, ctrl: true, logo: true },
    );
    // CapsLock (1<<16), NumericPad (1<<21), Help (1<<22), Function (1<<23) are ignored.
    let ignored = (1u64 << 16) | (1u64 << 21) | (1u64 << 22) | (1u64 << 23) | 0xffff;
    assert_eq!(mods_from_cocoa_flags(ignored), crate::Mods::NONE);
    assert_eq!(mods_from_cocoa_flags(ignored | NS_EVENT_MOD_OPTION), crate::Mods::ALT);
}

#[test]
fn drag_operations_and_single_op_map_cocoa_constants() {
    assert_eq!(drag_operations_from_ns_mask(NS_DRAG_OP_NONE), DragOperations::NONE);
    assert_eq!(drag_operations_from_ns_mask(NS_DRAG_OP_COPY), DragOperations::COPY);
    assert_eq!(drag_operations_from_ns_mask(NS_DRAG_OP_GENERIC), DragOperations::COPY);
    assert_eq!(drag_operations_from_ns_mask(NS_DRAG_OP_MOVE), DragOperations::MOVE);
    assert_eq!(drag_operations_from_ns_mask(NS_DRAG_OP_LINK), DragOperations::LINK);
    assert_eq!(
        drag_operations_from_ns_mask(NS_DRAG_OP_COPY | NS_DRAG_OP_MOVE | NS_DRAG_OP_LINK),
        DragOperations::ALL,
    );
    // Unsupported flags (e.g. Private=8, Delete=32) map to NONE.
    assert_eq!(drag_operations_from_ns_mask(8 | 32), DragOperations::NONE);

    assert_eq!(drag_operation_from_ns_op(NS_DRAG_OP_NONE), None);
    assert_eq!(drag_operation_from_ns_op(NS_DRAG_OP_COPY), Some(DragOperation::Copy));
    assert_eq!(drag_operation_from_ns_op(NS_DRAG_OP_GENERIC), Some(DragOperation::Copy));
    assert_eq!(drag_operation_from_ns_op(NS_DRAG_OP_MOVE), Some(DragOperation::Move));
    assert_eq!(drag_operation_from_ns_op(NS_DRAG_OP_LINK), Some(DragOperation::Link));
    assert_eq!(drag_operation_from_ns_op(8), None);
}

#[test]
fn ns_drag_operation_from_feedback_honours_refusal_preference_and_generic_fallback() {
    let all = NS_DRAG_OP_COPY | NS_DRAG_OP_MOVE | NS_DRAG_OP_LINK;
    assert_eq!(ns_drag_operation_from_feedback(all, &crate::DropFeedback::none()), NS_DRAG_OP_NONE);
    assert_eq!(ns_drag_operation_from_feedback(all, &crate::DropFeedback::copy()), NS_DRAG_OP_COPY);
    assert_eq!(ns_drag_operation_from_feedback(all, &crate::DropFeedback::move_files()), NS_DRAG_OP_MOVE);
    assert_eq!(ns_drag_operation_from_feedback(all, &crate::DropFeedback::link()), NS_DRAG_OP_LINK);

    // GENERIC falls back for COPY when COPY bit is absent.
    assert_eq!(
        ns_drag_operation_from_feedback(NS_DRAG_OP_GENERIC, &crate::DropFeedback::copy()),
        NS_DRAG_OP_GENERIC,
    );
    // Disjoint intersection yields NONE.
    assert_eq!(
        ns_drag_operation_from_feedback(NS_DRAG_OP_MOVE, &crate::DropFeedback::copy()),
        NS_DRAG_OP_NONE,
    );
    // When preferred is unavailable in source mask, pick first accepted op present.
    let prefer_move_or_link =
        crate::DropFeedback::move_files().accepts(DragOperations::MOVE | DragOperations::LINK);
    assert_eq!(
        ns_drag_operation_from_feedback(NS_DRAG_OP_LINK, &prefer_move_or_link),
        NS_DRAG_OP_LINK,
    );
    assert_eq!(
        ns_drag_operation_from_feedback(NS_DRAG_OP_MOVE | NS_DRAG_OP_LINK, &prefer_move_or_link),
        NS_DRAG_OP_MOVE,
    );
    // Unspecified preferred operation picks Copy, then Move, then Link.
    let accept_any = crate::DropFeedback::new(None).accepts(DragOperations::ALL);
    assert_eq!(
        ns_drag_operation_from_feedback(NS_DRAG_OP_MOVE | NS_DRAG_OP_LINK, &accept_any),
        NS_DRAG_OP_MOVE,
    );
    assert_eq!(ns_drag_operation_from_feedback(NS_DRAG_OP_LINK, &accept_any), NS_DRAG_OP_LINK);
    // Ask-only feedback is ignored on macOS; Ask + accepted falls back.
    assert_eq!(ns_drag_operation_from_feedback(all, &crate::DropFeedback::ask()), NS_DRAG_OP_NONE);
    let ask_or_copy = crate::DropFeedback::ask().accepts(DragOperations::COPY | DragOperations::ASK);
    assert_eq!(ns_drag_operation_from_feedback(all, &ask_or_copy), NS_DRAG_OP_COPY);
    assert_eq!(
        ns_drag_operation_from_feedback(NS_DRAG_OP_NONE, &crate::DropFeedback::copy()),
        NS_DRAG_OP_NONE,
    );
}

#[test]
fn file_drag_feedback_refusal_and_switching_controls_operation_and_prepare() {
    let mask = NS_DRAG_OP_COPY | NS_DRAG_OP_MOVE | NS_DRAG_OP_LINK;
    let mut dest = DestState::default();
    assert!(!dest.can_prepare_drop());

    // File drag enters: before first feedback frame, default is copy and prepare is allowed.
    dest.push_into(crate::window::FileStep::EnterWith {
        paths: vec![PathBuf::from("/tmp/a.png")],
        at: (10.0, 12.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::ALL,
        operation: None,
    });
    assert_eq!(dest.drag_state(), (true, false, None));
    assert_eq!(dest.resolve_ns_operation(mask), NS_DRAG_OP_COPY);
    assert!(dest.can_prepare_drop());

    // None feedback before evaluation must not clobber active state.
    dest.set_feedback(None);
    assert_eq!(dest.drag_state(), (true, false, None));
    assert!(dest.can_prepare_drop());

    // Refusing feedback on a FILE drag returns NONE and blocks prepare_for_drag_operation.
    dest.set_feedback(Some(&crate::DropFeedback::none()));
    assert_eq!(dest.drag_state(), (true, false, Some(false)));
    assert_eq!(dest.resolve_ns_operation(mask), NS_DRAG_OP_NONE);
    assert!(!dest.can_prepare_drop());

    // Switching from none -> copy / move / link updates resolved operation and re-allows drop.
    for (fb, expected) in [
        (crate::DropFeedback::copy(), NS_DRAG_OP_COPY),
        (crate::DropFeedback::move_files(), NS_DRAG_OP_MOVE),
        (crate::DropFeedback::link(), NS_DRAG_OP_LINK),
    ] {
        dest.set_feedback(Some(&fb));
        assert_eq!(dest.drag_state(), (true, false, Some(true)));
        assert_eq!(dest.resolve_ns_operation(mask), expected);
        assert!(dest.can_prepare_drop());
    }

    // Plain-text drag refusal works identically.
    dest.push_into(crate::window::FileStep::EnterTextWith {
        at: (1.0, 2.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::COPY,
        operation: None,
    });
    assert_eq!(dest.drag_state(), (true, true, None));
    dest.set_feedback(Some(&crate::DropFeedback::none()));
    assert_eq!(dest.drag_state(), (true, true, Some(false)));
    assert_eq!(dest.resolve_ns_operation(mask), NS_DRAG_OP_NONE);
    assert!(!dest.can_prepare_drop());
}

#[test]
fn push_into_coalesces_move_with_and_resets_feedback_on_leave_and_drop_with() {
    use crate::window::FileStep;

    let mut dest = DestState::default();
    dest.push_into(FileStep::EnterWith {
        paths: vec![PathBuf::from("/tmp/a.txt")],
        at: (0.0, 0.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::COPY | DragOperations::MOVE,
        operation: None,
    });
    dest.set_feedback(Some(&crate::DropFeedback::move_files()));
    dest.push_into(FileStep::MoveWith {
        at: (5.0, 6.0),
        mods: crate::Mods::SHIFT,
        allowed: DragOperations::COPY | DragOperations::MOVE,
        operation: None,
    });
    dest.push_into(FileStep::MoveWith {
        at: (20.0, 25.0),
        mods: crate::Mods::ALT,
        allowed: DragOperations::COPY | DragOperations::MOVE,
        operation: None,
    });
    assert_eq!(dest.steps.len(), 2);
    assert_eq!(
        dest.steps[1],
        FileStep::MoveWith {
            at: (20.0, 25.0),
            mods: crate::Mods::ALT,
            allowed: DragOperations::COPY | DragOperations::MOVE,
            operation: None,
        },
    );
    // Move preserves feedback state.
    assert_eq!(dest.drag_state(), (true, false, Some(true)));

    // DropWith clears over, over_text, and feedback_ops.
    dest.push_into(FileStep::DropWith {
        paths: vec![PathBuf::from("/tmp/a.txt")],
        at: (20.0, 25.0),
        mods: crate::Mods::ALT,
        allowed: DragOperations::COPY | DragOperations::MOVE,
        operation: Some(DragOperation::Move),
    });
    assert_eq!(dest.drag_state(), (false, false, None));

    // Leave also clears feedback_ops; Move after MoveWith coalesces too.
    dest.push_into(FileStep::EnterTextWith {
        at: (1.0, 1.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::COPY,
        operation: None,
    });
    dest.set_feedback(Some(&crate::DropFeedback::none()));
    dest.push_into(FileStep::Move((2.0, 3.0)));
    dest.push_into(FileStep::MoveWith {
        at: (4.0, 5.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::COPY,
        operation: None,
    });
    assert!(matches!(dest.steps.last(), Some(FileStep::MoveWith { at: (4.0, 5.0), .. })));
    dest.push_into(FileStep::Leave);
    assert_eq!(dest.drag_state(), (false, false, None));

    // Feedback pushed after leave is ignored.
    dest.set_feedback(Some(&crate::DropFeedback::copy()));
    assert_eq!(dest.drag_state(), (false, false, None));
}

#[test]
fn hover_gen_and_feedback_gen_track_fresh_vs_stale_feedback() {
    use crate::window::FileStep;

    let mut dest = DestState::default();
    assert_eq!(dest.hover_gen, 0);
    assert_eq!(dest.feedback_gen, None);
    assert!(!dest.has_fresh_feedback());

    dest.push_into(FileStep::EnterWith {
        paths: vec![PathBuf::from("/tmp/a.png")],
        at: (10.0, 20.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::ALL,
        operation: None,
    });
    let enter_gen = dest.hover_gen;
    assert!(enter_gen >= 1);
    assert!(!dest.has_fresh_feedback());

    dest.set_feedback(Some(&crate::DropFeedback::copy()));
    assert_eq!(dest.feedback_gen, Some(enter_gen));
    assert!(dest.has_fresh_feedback());

    // An un-evaluated hover frame must not clobber freshness.
    dest.set_feedback(None);
    assert!(dest.has_fresh_feedback());

    // Moving to the same position with the same modifiers keeps feedback fresh.
    dest.push_into(FileStep::MoveWith {
        at: (10.0, 20.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::ALL,
        operation: None,
    });
    assert_eq!(dest.hover_gen, enter_gen);
    assert!(dest.has_fresh_feedback());

    // Crossing to a new point marks cached feedback stale until runtime answers.
    dest.push_into(FileStep::MoveWith {
        at: (40.0, 20.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::ALL,
        operation: None,
    });
    let moved_gen = dest.hover_gen;
    assert!(moved_gen > enter_gen);
    assert!(!dest.has_fresh_feedback());

    dest.set_feedback(Some(&crate::DropFeedback::none()));
    assert_eq!(dest.feedback_gen, Some(moved_gen));
    assert!(dest.has_fresh_feedback());

    // Changing modifiers at the same point also marks cached feedback stale.
    dest.push_into(FileStep::MoveWith {
        at: (40.0, 20.0),
        mods: crate::Mods::SHIFT,
        allowed: DragOperations::ALL,
        operation: None,
    });
    assert!(dest.hover_gen > moved_gen);
    assert!(!dest.has_fresh_feedback());

    dest.set_feedback(Some(&crate::DropFeedback::move_files()));
    assert!(dest.has_fresh_feedback());

    // Leaving clears feedback_gen and resets freshness without resetting hover_gen.
    let gen_before_leave = dest.hover_gen;
    dest.push_into(FileStep::Leave);
    assert_eq!(dest.hover_gen, gen_before_leave);
    assert_eq!(dest.feedback_gen, None);
    assert!(!dest.has_fresh_feedback());
    assert_eq!(dest.last_at, None);
    assert_eq!(dest.last_mods, crate::Mods::NONE);

    // Entering a new drag bumps hover_gen past the previous drag.
    dest.push_into(FileStep::EnterTextWith {
        at: (5.0, 5.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::COPY,
        operation: None,
    });
    assert!(dest.hover_gen > gen_before_leave);
    assert!(!dest.has_fresh_feedback());

    // DropMeta defaults to operation: None so macOS never commits a stale/default operation.
    assert_eq!(DropMeta::default().operation, None);
}

#[test]
fn multi_op_feedback_respects_shift_and_alt_modifiers_while_explicit_preference_wins() {
    let all = NS_DRAG_OP_COPY | NS_DRAG_OP_MOVE | NS_DRAG_OP_LINK;
    let accept_all = crate::DropFeedback::new(None).accepts(DragOperations::ALL);
    let ctrl = crate::Mods { ctrl: true, ..crate::Mods::NONE };
    let ctrl_shift = crate::Mods { ctrl: true, shift: true, ..crate::Mods::NONE };

    assert_eq!(ns_drag_operation_from_feedback_with_mods(all, &accept_all, crate::Mods::NONE), NS_DRAG_OP_COPY);
    assert_eq!(ns_drag_operation_from_feedback_with_mods(all, &accept_all, crate::Mods::SHIFT), NS_DRAG_OP_MOVE);
    assert_eq!(ns_drag_operation_from_feedback_with_mods(all, &accept_all, crate::Mods::ALT), NS_DRAG_OP_LINK);
    assert_eq!(ns_drag_operation_from_feedback_with_mods(all, &accept_all, ctrl_shift), NS_DRAG_OP_LINK);
    assert_eq!(ns_drag_operation_from_feedback_with_mods(all, &accept_all, ctrl), NS_DRAG_OP_COPY);

    // Explicit preference wins when accepted and offered by the source.
    let prefer_move = crate::DropFeedback::move_files().accepts(DragOperations::ALL);
    assert_eq!(ns_drag_operation_from_feedback_with_mods(all, &prefer_move, crate::Mods::ALT), NS_DRAG_OP_MOVE);
    let prefer_copy = crate::DropFeedback::copy().accepts(DragOperations::ALL);
    assert_eq!(ns_drag_operation_from_feedback_with_mods(all, &prefer_copy, crate::Mods::SHIFT), NS_DRAG_OP_COPY);

    // When explicit preference is absent from source_mask, fall back via modifier precedence.
    let move_or_link = NS_DRAG_OP_MOVE | NS_DRAG_OP_LINK;
    assert_eq!(ns_drag_operation_from_feedback_with_mods(move_or_link, &prefer_copy, crate::Mods::ALT), NS_DRAG_OP_LINK);
    assert_eq!(ns_drag_operation_from_feedback_with_mods(move_or_link, &prefer_copy, crate::Mods::SHIFT), NS_DRAG_OP_MOVE);

    // DestState and prepare helpers delegate to modifier-aware resolution.
    let mut dest = DestState::default();
    dest.push_into(crate::window::FileStep::EnterWith {
        paths: vec![PathBuf::from("/tmp/a.png")],
        at: (1.0, 2.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::ALL,
        operation: None,
    });
    dest.set_feedback(Some(&accept_all));
    assert_eq!(dest.resolve_ns_operation_with_mods(all, crate::Mods::NONE), NS_DRAG_OP_COPY);
    assert_eq!(dest.resolve_ns_operation_with_mods(all, crate::Mods::SHIFT), NS_DRAG_OP_MOVE);
    assert_eq!(dest.resolve_ns_operation_with_mods(all, crate::Mods::ALT), NS_DRAG_OP_LINK);
    assert!(can_prepare_drop_with_mask_and_mods(true, all, dest.feedback_ops, crate::Mods::SHIFT));
    dest.set_feedback(Some(&crate::DropFeedback::none()));
    assert!(!can_prepare_drop_with_mask_and_mods(true, all, dest.feedback_ops, crate::Mods::SHIFT));
    assert_eq!(resolve_ns_operation_with_mods(all, dest.feedback_ops, crate::Mods::ALT), NS_DRAG_OP_NONE);
}

#[test]
fn late_async_drop_does_not_clear_a_newer_drag_in_the_same_window() {
    use crate::window::FileStep;

    let mut dest = DestState::default();
    assert_eq!(dest.drag_id, 0);

    // Drag 1 enters and starts an async drop (clearing over while keeping drag_id = 1).
    dest.push_into(FileStep::EnterWith {
        paths: vec![PathBuf::from("/tmp/first.png")],
        at: (10.0, 10.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::ALL,
        operation: None,
    });
    let old_drag_id = dest.drag_id;
    assert_eq!(old_drag_id, 1);
    dest.clear_over();
    assert_eq!(dest.drag_id, old_drag_id);

    // Drag 2 enters while drag 1's async promise/image write is still running.
    dest.push_into(FileStep::EnterTextWith {
        at: (30.0, 40.0),
        mods: crate::Mods::SHIFT,
        allowed: DragOperations::COPY | DragOperations::MOVE,
        operation: None,
    });
    let new_drag_id = dest.drag_id;
    assert_ne!(new_drag_id, old_drag_id);
    dest.set_feedback(Some(&crate::DropFeedback::move_files()));
    dest.push_into(FileStep::MoveWith {
        at: (35.0, 45.0),
        mods: crate::Mods::SHIFT,
        allowed: DragOperations::COPY | DragOperations::MOVE,
        operation: None,
    });
    dest.set_feedback(Some(&crate::DropFeedback::move_files()));
    let new_hover_gen = dest.hover_gen;
    let new_feedback = dest.feedback_ops;
    let steps_before = dest.steps.len();

    // Drag 1 finishes late: converts to DropDetachedWith without disturbing drag 2.
    let late_step = FileStep::DropWith {
        paths: vec![PathBuf::from("/tmp/first.png")],
        at: (10.0, 10.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::ALL,
        operation: None,
    };
    dest.push_completed_drop(old_drag_id, late_step);

    assert_eq!(dest.steps.len(), steps_before + 1);
    assert_eq!(
        dest.steps.last(),
        Some(&FileStep::DropDetachedWith {
            paths: vec![PathBuf::from("/tmp/first.png")],
            at: (10.0, 10.0),
            mods: crate::Mods::NONE,
            allowed: DragOperations::ALL,
            operation: None,
        })
    );
    assert_eq!(dest.drag_id, new_drag_id);
    assert_eq!(dest.hover_gen, new_hover_gen);
    assert_eq!(dest.feedback_gen, Some(new_hover_gen));
    assert!(dest.has_fresh_feedback());
    assert_eq!(dest.drag_state(), (true, true, Some(true)));
    assert_eq!(dest.feedback_ops, new_feedback);
    assert_eq!(dest.last_at, Some((35.0, 45.0)));
    assert_eq!(dest.last_mods, crate::Mods::SHIFT);

    // A failed late completion for drag 1 (FileStep::Leave) is ignored completely so it cannot
    // clear drag 2 in native or runtime state.
    let steps_before_leave = dest.steps.len();
    dest.push_completed_drop(old_drag_id, FileStep::Leave);
    assert_eq!(dest.steps.len(), steps_before_leave);
    assert_eq!(dest.drag_state(), (true, true, Some(true)));

    // Moving drag 2 to a new coordinate makes cached feedback stale for commit-time checks
    // (`effective_feedback` returns None until set_feedback runs for the new hover_gen).
    dest.set_feedback(Some(&crate::DropFeedback::none()));
    assert!(dest.effective_feedback((35.0, 45.0), crate::Mods::SHIFT).is_some_and(DragFeedbackOps::is_refused));
    dest.push_into(FileStep::MoveWith {
        at: (60.0, 70.0),
        mods: crate::Mods::SHIFT,
        allowed: DragOperations::COPY | DragOperations::MOVE,
        operation: None,
    });
    assert!(!dest.has_fresh_feedback());
    assert_eq!(dest.effective_feedback((60.0, 70.0), crate::Mods::SHIFT), None);
    assert!(can_prepare_drop_with_mask_and_mods(
        true,
        NS_DRAG_OP_COPY | NS_DRAG_OP_MOVE,
        dest.effective_feedback((60.0, 70.0), crate::Mods::SHIFT),
        crate::Mods::SHIFT,
    ));
    // Move-only and link-only source masks must also stay committable when feedback is stale.
    assert_eq!(
        resolve_ns_operation_with_mods(
            NS_DRAG_OP_MOVE,
            dest.effective_feedback((60.0, 70.0), crate::Mods::SHIFT),
            crate::Mods::SHIFT,
        ),
        NS_DRAG_OP_MOVE
    );
    assert_eq!(
        resolve_ns_operation_with_mods(
            NS_DRAG_OP_LINK,
            dest.effective_feedback((60.0, 70.0), crate::Mods::NONE),
            crate::Mods::NONE,
        ),
        NS_DRAG_OP_LINK
    );

    // Drag 2 finishing normally clears over and feedback state.
    let final_step = FileStep::DropTextWith {
        text: "hello".into(),
        at: (60.0, 70.0),
        mods: crate::Mods::SHIFT,
        allowed: DragOperations::COPY | DragOperations::MOVE,
        operation: None,
    };
    dest.push_completed_drop(new_drag_id, final_step.clone());
    assert_eq!(dest.steps.last(), Some(&final_step));
    assert_eq!(dest.drag_state(), (false, false, None));
    assert_eq!(dest.feedback_gen, None);
    assert!(!dest.has_fresh_feedback());
    assert_eq!(dest.drag_id, new_drag_id);
}

#[test]
fn detached_late_async_drop_delivers_files_without_clearing_newer_runtime_hover() {
    use crate::{App, AppSpec, El, Env, col, el};
    use rune_host::window::{FileDrop, FileStep};

    #[derive(Default)]
    struct State {
        dropped: Vec<Vec<PathBuf>>,
        hovered: Vec<bool>,
        file_drag_events: Vec<bool>,
    }

    fn view(_: &State, _: &mut crate::Cx<State>) -> El {
        col().w(200.0).h(200.0).child(
            el().key("drop-zone")
                .w(200.0)
                .h(200.0)
                .on_drop_hover(|s: &mut State, over, _| s.hovered.push(over))
                .on_drop_files(|s: &mut State, paths, _| s.dropped.push(paths.to_vec())),
        )
    }

    let spec = AppSpec::new("detached-drop", (200.0, 200.0), State::default, view);
    let app = App::new(spec).on_file_drag(|s, active, _| s.file_drag_events.push(active));
    let mut rt = app.headless_runtime((200.0, 200.0), Env::new(true, 1.0));
    rt.frame(0.0);

    let mut host_drop = FileDrop::default();
    let mut dest = DestState::default();
    dest.push_into(FileStep::EnterWith {
        paths: vec![PathBuf::from("/tmp/drag1.png")],
        at: (50.0, 50.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::COPY,
        operation: None,
    });
    let drag1 = dest.drag_id;
    dest.clear_over();
    dest.steps.clear();

    dest.push_into(FileStep::EnterWith {
        paths: vec![PathBuf::from("/tmp/drag2.png")],
        at: (60.0, 60.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::COPY,
        operation: None,
    });
    let steps = std::mem::take(&mut dest.steps);
    host_drop.dispatch_steps(rt.core_mut(), steps, |_| None, |_| None);
    rt.frame(0.0);
    assert!(rt.core().dragging_files());
    assert_eq!(rt.core().drop_hovered().as_deref(), Some("drop-zone"));
    assert_eq!(rt.state.file_drag_events, vec![true]);

    // Late async completion from drag #1 arrives while drag #2 is still hovering.
    dest.push_completed_drop(
        drag1,
        FileStep::DropWith {
            paths: vec![PathBuf::from("/tmp/drag1.png")],
            at: (50.0, 50.0),
            mods: crate::Mods::NONE,
            allowed: DragOperations::COPY,
            operation: None,
        },
    );
    // Also queue a failed late completion (Leave) from drag #1 — must be dropped.
    dest.push_completed_drop(drag1, FileStep::Leave);
    let steps = std::mem::take(&mut dest.steps);
    host_drop.dispatch_steps(rt.core_mut(), steps, |_| None, |_| None);
    rt.frame(0.0);

    // Drag #1's files were delivered, AND drag #2 is still actively hovering and never saw
    // hover=false or on_file_drag(false).
    assert_eq!(rt.state.dropped, vec![vec![PathBuf::from("/tmp/drag1.png")]]);
    assert!(rt.core().dragging_files(), "newer drag hover must survive late detached drop");
    assert_eq!(rt.core().drop_hovered().as_deref(), Some("drop-zone"));
    assert_eq!(rt.state.hovered, vec![true], "newer drag must not receive spurious hover=false");
    assert_eq!(
        rt.state.file_drag_events,
        vec![true],
        "detached drop must not fire on_file_drag(false) for a newer active drag"
    );

    // Subsequent move on drag #2 still updates cleanly in runtime.
    dest.push_into(FileStep::MoveWith {
        at: (80.0, 80.0),
        mods: crate::Mods::NONE,
        allowed: DragOperations::COPY,
        operation: None,
    });
    let steps = std::mem::take(&mut dest.steps);
    host_drop.dispatch_steps(rt.core_mut(), steps, |_| None, |_| None);
    rt.frame(0.0);
    assert!(rt.core().dragging_files());
}

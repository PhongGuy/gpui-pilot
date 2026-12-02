//! Held keys on the pilot platform: `key` with a phase, and held modifiers on pointer events.

mod common;

use std::time::Duration;

use common::{Harness, first_frame, with_demo};
use gpui_kit::{AppContext as _, point, px};
use gpui_pilot_host::{
    Pilot, click_events, dispatch_events, dispatch_keystrokes, drag_move, drag_press, drag_release,
    parse_keys, settle,
};
use gpui_pilot_protocol::{
    ErrorCode, KeyPhase, MouseButton, Outcome, Reply, Request, Segment, Target,
};

async fn open_board(h: &mut Harness) {
    h.demo.update(&mut h.cx, |demo, cx| {
        demo.configure(&["--board".to_string()]);
        cx.notify();
    });
    first_frame(h).await;
    let window = h.pilot_window();
    settle(&h.platform, &window, &h.cx, Duration::from_secs(2)).await;
}

fn line(h: &Harness) -> String {
    h.demo.read_with(&h.cx, |d, cx| d.state_line(cx))
}

/// Board-relative `(x, y)` in window coordinates, from the registered `board` element.
fn board_at(h: &mut Harness, x: f32, y: f32) -> gpui_kit::Point<gpui_kit::Pixels> {
    let wanted = gpui_kit::ElementId::Name("board".into());
    let origin = h
        .window
        .update(&mut h.cx, |_, window, _| {
            gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .find(|s| s.path().last() == Some(&wanted))
                .expect("the board is registered")
                .bounds()
                .origin
        })
        .expect("the demo window is open");
    point(origin.x + px(x), origin.y + px(y))
}

async fn raw(h: &mut Harness, events: Vec<gpui_kit::PlatformInput>) {
    h.cx.update_window(h.window.into(), |_, window, cx| {
        dispatch_events(window, cx, events)
    })
    .expect("the demo window is open");
    let window = h.pilot_window();
    settle(&h.platform, &window, &h.cx, Duration::from_secs(2)).await;
}

#[test]
fn the_board_logs_keys_move_modifiers_and_pans_with_space() {
    let (logged, panned, size) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let left = gpui_kit::MouseButton::Left;
        // Board (500, 250) is empty (the board is 600x300; shapes reach x 530 only above
        // y 110); the press focuses the board.
        let empty = board_at(&mut h, 500., 250.);
        raw(
            &mut h,
            click_events(empty, left, 1, Default::default(), Default::default()),
        )
        .await;
        let keys = parse_keys("ctrl-z").unwrap();
        h.cx.update_window(h.window.into(), |_, w, cx| dispatch_keystrokes(w, cx, keys))
            .unwrap();
        let logged = line(&h);
        // Space down by hand (a KeyDown only), then a left drag over the empty board.
        let space = gpui_kit::PlatformInput::KeyDown(gpui_kit::KeyDownEvent {
            keystroke: gpui_kit::Keystroke::parse("space").unwrap(),
            is_held: false,
            prefer_character_input: false,
        });
        raw(&mut h, vec![space]).await;
        let shift = gpui_kit::Modifiers {
            shift: true,
            ..Default::default()
        };
        let to = point(empty.x + px(60.), empty.y + px(40.));
        raw(&mut h, drag_press(empty, left, shift)).await;
        raw(&mut h, vec![drag_move(to, left, shift)]).await;
        raw(&mut h, drag_release(to, left, shift, Default::default())).await;
        let panned = line(&h);
        let size = h.demo.read_with(&h.cx, |d, _| {
            let s = d.shape("shape-1").unwrap();
            (s.w, s.h)
        });
        (logged, panned, size)
    });
    assert!(logged.ends_with(" keys=ctrl-z-down,ctrl-z-up"), "{logged}");
    assert!(
        panned.ends_with(" keys=ctrl-z-down,ctrl-z-up,space-down move_mods=shift pan=60,40"),
        "{panned}"
    );
    assert_eq!(size, (200., 140.), "a pan moves no shape");
}

fn id(text: &str) -> Target {
    Target::Id {
        id: vec![Segment::Str(text.into())],
    }
}

fn key(keys: &str, phase: Option<KeyPhase>) -> Request {
    Request::Key {
        keys: keys.into(),
        settle_ms: 500,
        phase,
    }
}

fn held_of(outcome: &Outcome) -> Vec<String> {
    match outcome {
        Outcome::Ok(Reply::Key { held, .. }) => held.clone(),
        other => panic!("expected a key reply: {other:?}"),
    }
}

fn code_of(outcome: &Outcome) -> ErrorCode {
    match outcome {
        Outcome::Err(e) => e.code,
        other => panic!("expected an error: {other:?}"),
    }
}

#[test]
fn held_keys_go_down_once_and_up_on_release() {
    let (down, partial, up, log) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let empty = board_at(&mut h, 500., 250.);
        let pilot = Pilot::new(h.platform.clone());
        let at = Target::Point {
            x: f32::from(empty.x),
            y: f32::from(empty.y),
        };
        let click = Request::Click {
            target: at,
            button: MouseButton::Left,
            count: 1,
            modifiers: Vec::new(),
            timeout_ms: 1000,
            settle_ms: 500,
        };
        assert!(matches!(
            pilot.handle(click, &mut h.cx).await,
            Outcome::Ok(_)
        ));
        let down = held_of(
            &pilot
                .handle(key("shift space", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        h.cx.background_executor()
            .timer(Duration::from_millis(600))
            .await;
        let partial = held_of(
            &pilot
                .handle(key("space", Some(KeyPhase::Up)), &mut h.cx)
                .await,
        );
        let up = held_of(
            &pilot
                .handle(key("shift", Some(KeyPhase::Up)), &mut h.cx)
                .await,
        );
        (down, partial, up, line(&h))
    });
    assert_eq!(down, ["shift", "space"]);
    assert_eq!(partial, ["shift"]);
    assert!(up.is_empty());
    assert!(
        log.ends_with(" keys=shift-space-down,shift-space-up"),
        "one KeyDown, no repeat: {log}"
    );
}

#[test]
fn releasing_shift_keeps_space_and_clears_the_modifiers() {
    let mods = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        held_of(
            &pilot
                .handle(key("shift space", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        held_of(
            &pilot
                .handle(key("shift", Some(KeyPhase::Up)), &mut h.cx)
                .await,
        );
        let mods = h.window.update(&mut h.cx, |_, w, _| w.modifiers()).unwrap();
        held_of(
            &pilot
                .handle(key("space", Some(KeyPhase::Up)), &mut h.cx)
                .await,
        );
        mods
    });
    assert!(!mods.shift && !mods.control, "{mods:?}");
}

#[test]
fn bad_tokens_are_refused_and_change_nothing() {
    let (codes, still) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        held_of(
            &pilot
                .handle(key("space", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        let mut codes = Vec::new();
        for (keys, phase) in [
            ("ctrl-a", KeyPhase::Down),
            ("A", KeyPhase::Down),
            ("fn", KeyPhase::Down),
            ("space", KeyPhase::Down),
            ("a", KeyPhase::Down),
            ("shift a", KeyPhase::Down),
            ("shift", KeyPhase::Up),
        ] {
            codes.push(code_of(
                &pilot.handle(key(keys, Some(phase)), &mut h.cx).await,
            ));
        }
        codes.push(code_of(&pilot.handle(key("space", None), &mut h.cx).await));
        let still = held_of(
            &pilot
                .handle(key("ctrl", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        (codes, still)
    });
    use ErrorCode::{InvalidArgument as Arg, InvalidKeystroke as Stroke};
    assert_eq!(codes, [Stroke, Stroke, Stroke, Arg, Arg, Arg, Arg, Arg]);
    assert_eq!(
        still,
        ["space", "ctrl"],
        "the refused `shift a` held nothing"
    );
}

#[test]
fn a_full_press_folds_in_held_ctrl() {
    let log = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let empty = board_at(&mut h, 500., 250.);
        raw(
            &mut h,
            gpui_pilot_host::click_events(
                empty,
                gpui_kit::MouseButton::Left,
                1,
                Default::default(),
                Default::default(),
            ),
        )
        .await;
        let pilot = Pilot::new(h.platform.clone());
        held_of(
            &pilot
                .handle(key("ctrl", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        assert!(matches!(
            pilot.handle(key("z", None), &mut h.cx).await,
            Outcome::Ok(_)
        ));
        held_of(
            &pilot
                .handle(key("ctrl", Some(KeyPhase::Up)), &mut h.cx)
                .await,
        );
        line(&h)
    });
    assert!(log.ends_with(" keys=ctrl-z-down,ctrl-z-up"), "{log}");
}

#[test]
fn type_and_drop_are_refused_while_keys_are_held() {
    let (typed, dropped, name) = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        held_of(
            &pilot
                .handle(key("shift", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        let typed = pilot
            .handle(
                Request::Type {
                    text: "hi".into(),
                    target: Some(id("name")),
                    timeout_ms: 1000,
                    settle_ms: 0,
                },
                &mut h.cx,
            )
            .await;
        let dropped = pilot
            .handle(
                Request::Drop {
                    target: id("name"),
                    paths: vec!["/x".into()],
                    cancel: false,
                    timeout_ms: 1000,
                    settle_ms: 0,
                },
                &mut h.cx,
            )
            .await;
        let name = h.demo.read_with(&h.cx, |d, cx| d.name_text(cx));
        (typed, dropped, name)
    });
    for outcome in [&typed, &dropped] {
        assert!(
            matches!(outcome, Outcome::Err(e) if e.code == ErrorCode::InvalidArgument
            && e.message.contains("keys are held; release them with key")),
            "{outcome:?}"
        );
    }
    assert_eq!(name, "");
}

#[test]
fn a_release_passes_a_pending_prompt_but_a_hold_does_not() {
    let (released, held) = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        held_of(
            &pilot
                .handle(key("shift", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        common::click_id(&mut h, "ask").await;
        let released = pilot
            .handle(key("shift", Some(KeyPhase::Up)), &mut h.cx)
            .await;
        let held = pilot
            .handle(key("ctrl", Some(KeyPhase::Down)), &mut h.cx)
            .await;
        (released, held)
    });
    assert!(held_of(&released).is_empty());
    assert_eq!(code_of(&held), ErrorCode::Occluded);
}

#[test]
fn cmd_and_win_are_held_as_super() {
    let (cmd, win) = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        let cmd = held_of(
            &pilot
                .handle(key("cmd", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        held_of(
            &pilot
                .handle(key("super", Some(KeyPhase::Up)), &mut h.cx)
                .await,
        );
        let win = held_of(
            &pilot
                .handle(key("win", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        (cmd, win)
    });
    assert_eq!(cmd, ["super"]);
    assert_eq!(win, ["super"]);
}

#[test]
fn an_untargeted_type_is_refused_while_keys_are_held() {
    let typed = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        held_of(
            &pilot
                .handle(key("shift", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        let request = Request::Type {
            text: "hi".into(),
            target: None,
            timeout_ms: 1000,
            settle_ms: 0,
        };
        pilot.handle(request, &mut h.cx).await
    });
    assert!(
        matches!(&typed, Outcome::Err(e) if e.code == ErrorCode::InvalidArgument
        && e.message.contains("keys are held; release them with key")),
        "{typed:?}"
    );
}

#[test]
fn a_full_press_of_alt_returns_to_the_held_shift() {
    let (mods, held) = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        held_of(
            &pilot
                .handle(key("shift", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        let held = held_of(&pilot.handle(key("alt", None), &mut h.cx).await);
        let mods = h.window.update(&mut h.cx, |_, w, _| w.modifiers()).unwrap();
        (mods, held)
    });
    assert!(
        mods.shift && !mods.alt && !mods.control && !mods.platform,
        "{mods:?}"
    );
    assert_eq!(held, ["shift"]);
}

fn held_drag(
    from: Target,
    to: Target,
    modifiers: Vec<gpui_pilot_protocol::Modifier>,
    hold: bool,
) -> Request {
    Request::Drag {
        from,
        to,
        steps: 4,
        button: MouseButton::Left,
        modifiers,
        hold,
        timeout_ms: 1000,
        settle_ms: 1000,
    }
}

fn drag_on(to: Option<Target>, hold: bool) -> Request {
    Request::DragOn {
        to,
        steps: 2,
        button: None,
        hold,
        timeout_ms: 1000,
        settle_ms: 1000,
    }
}

fn pt(p: gpui_kit::Point<gpui_kit::Pixels>) -> Target {
    Target::Point {
        x: f32::from(p.x),
        y: f32::from(p.y),
    }
}

#[test]
fn shift_held_reaches_every_step_of_a_held_drag() {
    let (mid, end, mods) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        held_of(
            &pilot
                .handle(key("shift", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        let a = board_at(&mut h, 300., 200.);
        let b = board_at(&mut h, 340., 230.);
        assert!(matches!(
            pilot
                .handle(
                    held_drag(id("handle-1-se"), pt(a), Vec::new(), true),
                    &mut h.cx
                )
                .await,
            Outcome::Ok(Reply::Drag { held: true, .. })
        ));
        let mid = line(&h);
        assert!(matches!(
            pilot.handle(drag_on(Some(pt(b)), false), &mut h.cx).await,
            Outcome::Ok(_)
        ));
        let end = line(&h);
        let mods = h.window.update(&mut h.cx, |_, w, _| w.modifiers()).unwrap();
        held_of(
            &pilot
                .handle(key("shift", Some(KeyPhase::Up)), &mut h.cx)
                .await,
        );
        (mid, end, mods)
    });
    assert!(
        mid.contains(" down=shift ") && mid.ends_with(" move_mods=shift"),
        "{mid}"
    );
    assert!(
        end.contains(" up=shift ")
            && end.contains(" resized=1 ")
            && end.ends_with(" move_mods=shift"),
        "{end}"
    );
    assert!(
        mods.shift,
        "the window still sees Shift after the drag: {mods:?}"
    );
}

#[test]
fn own_modifiers_join_the_held_set_and_the_held_set_remains() {
    let (line_after, mods) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        held_of(
            &pilot
                .handle(key("shift", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        let a = board_at(&mut h, 300., 200.);
        let ctrl = vec![gpui_pilot_protocol::Modifier::Ctrl];
        assert!(matches!(
            pilot
                .handle(held_drag(id("handle-1-se"), pt(a), ctrl, false), &mut h.cx)
                .await,
            Outcome::Ok(_)
        ));
        let mods = h.window.update(&mut h.cx, |_, w, _| w.modifiers()).unwrap();
        (line(&h), mods)
    });
    assert!(
        line_after.contains(" down=ctrl+shift up=ctrl+shift"),
        "{line_after}"
    );
    assert!(mods.shift && !mods.control, "{mods:?}");
}

#[test]
fn space_and_a_left_drag_pan_the_board() {
    let (pan, size) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let from = board_at(&mut h, 500., 250.);
        let to = board_at(&mut h, 560., 290.);
        let focus = Request::Click {
            target: pt(from),
            button: MouseButton::Left,
            count: 1,
            modifiers: Vec::new(),
            timeout_ms: 1000,
            settle_ms: 500,
        };
        assert!(matches!(
            pilot.handle(focus, &mut h.cx).await,
            Outcome::Ok(_)
        ));
        held_of(
            &pilot
                .handle(key("space", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        assert!(matches!(
            pilot
                .handle(held_drag(pt(from), pt(to), Vec::new(), false), &mut h.cx)
                .await,
            Outcome::Ok(_)
        ));
        held_of(
            &pilot
                .handle(key("space", Some(KeyPhase::Up)), &mut h.cx)
                .await,
        );
        h.demo.read_with(&h.cx, |d, _| {
            (d.pan, {
                let s = d.shape("shape-1").unwrap();
                (s.w, s.h)
            })
        })
    });
    assert_eq!(pan, (60., 40.));
    assert_eq!(size, (200., 140.));
}

#[test]
fn each_continued_step_names_where_it_started() {
    let (first, second, start_one, start_two, plain) =
        with_demo(640., 400., 1.0, |mut h| async move {
            open_board(&mut h).await;
            let pilot = Pilot::new(h.platform.clone());
            let a = board_at(&mut h, 300., 200.);
            let b = board_at(&mut h, 340., 230.);
            let c = board_at(&mut h, 360., 250.);
            let first = pilot
                .handle(
                    held_drag(id("handle-1-se"), pt(a), Vec::new(), true),
                    &mut h.cx,
                )
                .await;
            let second = pilot.handle(drag_on(Some(pt(b)), true), &mut h.cx).await;
            let third = pilot.handle(drag_on(Some(pt(c)), false), &mut h.cx).await;
            let start = |o: &Outcome| match o {
                Outcome::Ok(Reply::Drag { start, .. }) => start.clone(),
                other => panic!("{other:?}"),
            };
            let plain = pilot
                .handle(
                    held_drag(id("handle-1-se"), pt(a), Vec::new(), false),
                    &mut h.cx,
                )
                .await;
            (
                first,
                second.clone(),
                start(&second),
                start(&third),
                start(&plain),
            )
        });
    let to = |o: &Outcome| match o {
        Outcome::Ok(Reply::Drag { to, start, .. }) => (to.clone(), start.clone()),
        other => panic!("{other:?}"),
    };
    let (first_to, first_start) = to(&first);
    assert_eq!(first_start, None);
    assert_eq!(start_one, Some(Box::new(first_to)));
    assert_eq!(start_two, Some(Box::new(to(&second).0)));
    assert_eq!(plain, None);
}

#[test]
fn shift_held_across_a_click_arrives_with_it_and_stays() {
    let (line_after, mods) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        held_of(
            &pilot
                .handle(key("shift", Some(KeyPhase::Down)), &mut h.cx)
                .await,
        );
        let empty = board_at(&mut h, 500., 250.);
        let click = Request::Click {
            target: pt(empty),
            button: MouseButton::Left,
            count: 1,
            modifiers: Vec::new(),
            timeout_ms: 1000,
            settle_ms: 500,
        };
        assert!(matches!(
            pilot.handle(click, &mut h.cx).await,
            Outcome::Ok(_)
        ));
        let mods = h.window.update(&mut h.cx, |_, w, _| w.modifiers()).unwrap();
        (line(&h), mods)
    });
    assert!(line_after.contains(" down=shift up=shift"), "{line_after}");
    assert!(
        mods.shift,
        "the window still sees Shift after the click: {mods:?}"
    );
}

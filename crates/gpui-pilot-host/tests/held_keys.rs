//! Held keys on the pilot platform: `key` with a phase, and held modifiers on pointer events.

mod common;

use std::time::Duration;

use common::{Harness, first_frame, with_demo};
use gpui_kit::{AppContext as _, point, px};
use gpui_pilot_host::{
    click_events, dispatch_events, dispatch_keystrokes, drag_move, drag_press, drag_release,
    parse_keys, settle,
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
        raw(&mut h, click_events(empty, left, 1, Default::default())).await;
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
        raw(&mut h, drag_release(to, left, shift)).await;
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

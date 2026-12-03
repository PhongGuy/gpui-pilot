//! Input-method composition on the pilot platform: the input handler driven between ticks,
//! window activation, and the `compose` request.

mod common;

use std::time::Duration;

use common::{Harness, first_frame, with_demo};
use gpui_pilot_host::{INACTIVE_IDLE_MS, Pilot, settle, ticks_for};
use gpui_pilot_protocol::{MouseButton, Outcome, Request, Segment, Target};

async fn open_compose(h: &mut Harness) {
    h.demo.update(&mut h.cx, |demo, cx| {
        demo.configure(&["--compose".to_string()]);
        cx.notify();
    });
    first_frame(h).await;
    settled(h).await;
}

async fn settled(h: &Harness) {
    let window = h.pilot_window();
    settle(&h.platform, &window, &h.cx, Duration::from_secs(2)).await;
}

fn probe(h: &Harness) -> String {
    h.demo.read_with(&h.cx, |demo, cx| demo.compose_line(cx))
}

fn id(text: &str) -> Target {
    Target::Id {
        id: vec![Segment::Str(text.into())],
    }
}

fn click(target: Target) -> Request {
    Request::Click {
        target,
        button: MouseButton::Left,
        count: 1,
        modifiers: Vec::new(),
        timeout_ms: 1000,
        settle_ms: 500,
    }
}

#[test]
fn the_input_handler_marks_commits_and_cancels_between_ticks() {
    let (marked, preedit, committed, cancelled) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        assert!(matches!(
            pilot.handle(click(id("compose")), &mut h.cx).await,
            Outcome::Ok(_)
        ));
        let window = h.pilot_window();
        let marked = window
            .with_input_handler(|handler| {
                handler.replace_and_mark_text_in_range(None, "ni", None);
                handler.marked_text_range()
            })
            .expect("the focused textarea installed an input handler");
        settled(&h).await;
        let preedit = probe(&h);
        window
            .with_input_handler(|handler| {
                handler.replace_and_mark_text_in_range(None, "nih", None);
                handler.replace_text_in_range(None, "你");
            })
            .expect("still focused");
        settled(&h).await;
        let committed = probe(&h);
        window
            .with_input_handler(|handler| {
                handler.replace_and_mark_text_in_range(None, "ma", None);
                let range = handler.marked_text_range().expect("the preedit is marked");
                handler.replace_text_in_range(Some(range), "");
            })
            .expect("still focused");
        settled(&h).await;
        (marked, preedit, committed, probe(&h))
    });
    assert_eq!(marked, Some(0..2));
    assert_eq!(
        preedit,
        r#"compose text="ni" marked=true keys=0 seen=active press=none"#
    );
    assert_eq!(
        committed,
        r#"compose text="你" marked=false keys=0 seen=active press=none"#
    );
    assert_eq!(
        cancelled, committed,
        "a cancelled preedit leaves the text as it was"
    );
}

#[test]
fn nothing_focused_installs_no_input_handler() {
    let found = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        h.pilot_window().with_input_handler(|_| ()).is_some()
    });
    assert!(!found);
}

fn is_active(h: &mut Harness) -> bool {
    h.window
        .update(&mut h.cx, |_, window, _| window.is_window_active())
        .expect("the demo window is open")
}

fn bump(h: &mut Harness) {
    h.demo.update(&mut h.cx, |demo, cx| {
        demo.compose_keys += 1;
        cx.notify();
    });
}

#[test]
fn a_deactivated_window_stays_inactive_until_reactivated() {
    let (ticked, seen_off, back, seen_on) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let window = h.pilot_window();
        window.set_active(false);
        for _ in 0..5 {
            window.tick();
        }
        h.cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
        let ticked = is_active(&mut h);
        let seen_off = probe(&h);
        window.set_active(true);
        let back = is_active(&mut h);
        (ticked, seen_off, back, probe(&h))
    });
    assert!(!ticked, "a tick re-activated the window");
    assert!(
        seen_off.ends_with(" seen=inactive press=none"),
        "{seen_off}"
    );
    assert!(back);
    assert!(seen_on.ends_with(" seen=active press=none"), "{seen_on}");
}

#[test]
fn settling_an_inactive_window_waits_out_two_inactive_intervals() {
    let (active, inactive) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let window = h.pilot_window();
        let active = settle(&h.platform, &window, &h.cx, Duration::from_secs(2)).await;
        window.set_active(false);
        settle(&h.platform, &window, &h.cx, Duration::from_secs(2)).await;
        let inactive = settle(&h.platform, &window, &h.cx, Duration::from_secs(2)).await;
        (active, inactive)
    });
    let inactive_ticks = ticks_for(INACTIVE_IDLE_MS, 60);
    assert!(
        active.settled && active.ticks < inactive_ticks,
        "{active:?}"
    );
    assert!(
        inactive.settled && inactive.ticks >= inactive_ticks,
        "{inactive:?}"
    );
}

#[test]
fn an_app_change_made_while_inactive_is_in_the_settled_frame() {
    let (before, settled_hash, later) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let window = h.pilot_window();
        window.set_active(false);
        settle(&h.platform, &window, &h.cx, Duration::from_secs(2)).await;
        let before = window.last_frame().unwrap().unwrap().hash();
        // Draw one change now, so GPUI throttles the next one for its inactive interval.
        bump(&mut h);
        window.tick();
        bump(&mut h);
        let done = settle(&h.platform, &window, &h.cx, Duration::from_secs(2)).await;
        assert!(done.settled, "{done:?}");
        let settled_hash = window.last_frame().unwrap().unwrap().hash();
        h.cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let later = window.last_frame().unwrap().unwrap().hash();
        (before, settled_hash, later)
    });
    assert_ne!(before, settled_hash);
    assert_eq!(
        settled_hash, later,
        "settle returned before the throttled frame drew"
    );
}

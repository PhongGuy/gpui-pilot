//! Input-method composition on the pilot platform: the input handler driven between ticks,
//! window activation, and the `compose` request.

mod common;

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use common::{Harness, first_frame, with_demo};
use gpui_kit::AppContext as _;
use gpui_pilot_host::{INACTIVE_IDLE_MS, Pilot, settle, ticks_for};
use gpui_pilot_protocol::{
    ComposeEnd, ErrorCode, KeyPhase, MouseButton, Outcome, Reply, Request, Segment, Target,
    WaitUntil,
};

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

fn compose(text: Option<&str>, end: Option<ComposeEnd>, target: Option<Target>) -> Request {
    Request::Compose {
        text: text.map(str::to_owned),
        end,
        target,
        timeout_ms: 1000,
        settle_ms: 500,
    }
}

/// `(composing, marked, masked, active)` of a compose reply.
fn composed(outcome: &Outcome) -> (bool, Option<String>, bool, bool) {
    match outcome {
        Outcome::Ok(Reply::Compose {
            composing,
            marked,
            masked,
            active,
            ..
        }) => (*composing, marked.clone(), *masked, *active),
        other => panic!("expected a compose reply: {other:?}"),
    }
}

fn typing(text: &str, target: Option<Target>) -> Request {
    Request::Type {
        text: text.into(),
        target,
        timeout_ms: 1000,
        settle_ms: 500,
    }
}

#[test]
fn a_cancelled_preedit_leaves_the_text_and_sends_no_key() {
    let (open, cancelled, again, line) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let typed = pilot
            .handle(typing("ab", Some(id("compose"))), &mut h.cx)
            .await;
        assert!(matches!(typed, Outcome::Ok(_)), "{typed:?}");
        let open = composed(
            &pilot
                .handle(compose(Some("ni"), None, None), &mut h.cx)
                .await,
        );
        let cancel = compose(None, Some(ComposeEnd::Cancel), None);
        let cancelled = composed(&pilot.handle(cancel.clone(), &mut h.cx).await);
        // Still focused: a new preedit needs no click.
        let again = composed(
            &pilot
                .handle(compose(Some("x"), None, None), &mut h.cx)
                .await,
        );
        composed(&pilot.handle(cancel, &mut h.cx).await);
        (open, cancelled, again, probe(&h))
    });
    assert_eq!(open, (true, Some("ni".into()), false, true));
    assert_eq!(cancelled, (false, None, false, true));
    assert_eq!(again, (true, Some("x".into()), false, true));
    assert_eq!(
        line,
        r#"compose text="ab" marked=false keys=2 seen=active press=none"#
    );
}

#[test]
fn a_commit_replaces_the_preedit_and_a_one_byte_commit_is_a_key_down() {
    let (converted, one_byte, longer, stored) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let commit = |text: Option<&str>| compose(text, Some(ComposeEnd::Commit), None);
        let open = compose(Some("nihao"), None, Some(id("compose")));
        let opened = composed(&pilot.handle(open, &mut h.cx).await);
        assert_eq!(opened, (true, Some("nihao".into()), false, true));
        let done = composed(&pilot.handle(commit(Some("你好")), &mut h.cx).await);
        assert_eq!(done, (false, None, false, true));
        let converted = probe(&h);
        composed(
            &pilot
                .handle(compose(Some("x"), None, None), &mut h.cx)
                .await,
        );
        composed(&pilot.handle(commit(Some("y")), &mut h.cx).await);
        let one_byte = probe(&h);
        composed(&pilot.handle(commit(Some("zz")), &mut h.cx).await);
        let longer = probe(&h);
        composed(
            &pilot
                .handle(compose(Some("q"), None, None), &mut h.cx)
                .await,
        );
        composed(&pilot.handle(commit(None), &mut h.cx).await);
        (converted, one_byte, longer, probe(&h))
    });
    assert_eq!(
        converted,
        r#"compose text="你好" marked=false keys=0 seen=active press=none"#
    );
    assert_eq!(
        one_byte,
        r#"compose text="你好y" marked=false keys=1 seen=active press=none"#
    );
    assert_eq!(
        longer,
        r#"compose text="你好yzz" marked=false keys=1 seen=active press=none"#
    );
    assert_eq!(
        stored,
        r#"compose text="你好yzzq" marked=false keys=2 seen=active press=none"#
    );
}

#[test]
fn deactivate_deletes_the_preedit_before_the_window_goes_inactive() {
    let (gone, line, ticked, back, line_back) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let typed = pilot
            .handle(typing("ab", Some(id("compose"))), &mut h.cx)
            .await;
        assert!(matches!(typed, Outcome::Ok(_)), "{typed:?}");
        composed(
            &pilot
                .handle(compose(Some("ni"), None, None), &mut h.cx)
                .await,
        );
        let deactivate = compose(None, Some(ComposeEnd::Deactivate), None);
        let gone = composed(&pilot.handle(deactivate, &mut h.cx).await);
        let line = probe(&h);
        let window = h.pilot_window();
        for _ in 0..5 {
            window.tick();
        }
        let ticked = is_active(&mut h);
        let back = composed(
            &pilot
                .handle(compose(Some("x"), None, None), &mut h.cx)
                .await,
        );
        let line_back = probe(&h);
        composed(
            &pilot
                .handle(compose(None, Some(ComposeEnd::Cancel), None), &mut h.cx)
                .await,
        );
        (gone, line, ticked, back, line_back)
    });
    assert_eq!(gone, (false, None, false, false));
    assert_eq!(
        line,
        r#"compose text="ab" marked=false keys=2 seen=inactive press=none"#
    );
    assert!(!ticked);
    assert_eq!(
        back,
        (true, Some("x".into()), false, true),
        "a compose reactivates first"
    );
    assert_eq!(
        line_back,
        r#"compose text="abx" marked=true keys=2 seen=active press=none"#
    );
}

#[test]
fn an_idle_cancel_or_commit_is_refused_and_sends_nothing() {
    let (refused, line, active) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        assert!(matches!(
            pilot.handle(click(id("compose")), &mut h.cx).await,
            Outcome::Ok(_)
        ));
        let mut refused = Vec::new();
        for end in [ComposeEnd::Cancel, ComposeEnd::Commit] {
            match pilot
                .handle(compose(None, Some(end), None), &mut h.cx)
                .await
            {
                Outcome::Err(error) => refused.push((error.code, error.message)),
                other => panic!("expected a refusal: {other:?}"),
            }
        }
        (refused, probe(&h), is_active(&mut h))
    });
    for (code, message) in &refused {
        assert_eq!(*code, ErrorCode::InvalidArgument, "{message}");
        assert!(message.contains("nothing is composing"), "{message}");
    }
    assert_eq!(
        line,
        r#"compose text="" marked=false keys=0 seen=active press=none"#
    );
    assert!(active);
}

#[test]
fn an_idle_deactivate_takes_focus_and_leaves_the_text() {
    let (gone, line, keyed, line_keyed) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let typed = pilot
            .handle(typing("ab", Some(id("compose"))), &mut h.cx)
            .await;
        assert!(matches!(typed, Outcome::Ok(_)), "{typed:?}");
        let deactivate = compose(None, Some(ComposeEnd::Deactivate), None);
        let gone = composed(&pilot.handle(deactivate, &mut h.cx).await);
        let line = probe(&h);
        let key = Request::Key {
            keys: "x".into(),
            settle_ms: 200,
            phase: None,
        };
        assert!(matches!(pilot.handle(key, &mut h.cx).await, Outcome::Ok(_)));
        let keyed = is_active(&mut h);
        (gone, line, keyed, probe(&h))
    });
    assert_eq!(gone, (false, None, false, false));
    assert_eq!(
        line,
        r#"compose text="ab" marked=false keys=2 seen=inactive press=none"#
    );
    assert!(keyed, "a key gives the window focus back");
    assert_eq!(
        line_keyed,
        r#"compose text="abx" marked=false keys=3 seen=active press=none"#
    );
}

#[test]
fn deactivate_needs_no_focused_input() {
    let (gone, line, active) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let deactivate = compose(None, Some(ComposeEnd::Deactivate), None);
        let gone = composed(&pilot.handle(deactivate, &mut h.cx).await);
        (gone, probe(&h), is_active(&mut h))
    });
    assert_eq!(gone, (false, None, false, false));
    assert!(!active);
    assert_eq!(
        line,
        r#"compose text="" marked=false keys=0 seen=inactive press=none"#
    );
}

#[test]
fn a_second_deactivate_fires_no_activation_callback() {
    let (first, second, calls) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let calls = Rc::new(Cell::new(0u32));
        let counter = calls.clone();
        let demo = h.demo.clone();
        h.cx.update_window(h.window.into(), |_, window, cx| {
            demo.update(cx, |_, cx| {
                cx.observe_window_activation(window, move |_, _, _| {
                    counter.set(counter.get() + 1);
                })
                .detach();
            });
        })
        .expect("the demo window is open");
        let pilot = Pilot::new(h.platform.clone());
        let deactivate = compose(None, Some(ComposeEnd::Deactivate), None);
        let first = composed(&pilot.handle(deactivate.clone(), &mut h.cx).await);
        let second = composed(&pilot.handle(deactivate, &mut h.cx).await);
        (first, second, calls.get())
    });
    assert_eq!(first, (false, None, false, false));
    assert_eq!(second, (false, None, false, false));
    assert_eq!(calls, 1, "an inactive window lost focus a second time");
}

#[test]
fn a_masked_inputs_preedit_is_not_read_back() {
    let (open, during, done, after) = with_demo(640., 400., 1.0, |mut h| async move {
        h.demo.update(&mut h.cx, |demo, cx| {
            demo.configure(&["--secret".to_string()]);
            cx.notify();
        });
        first_frame(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        let open = composed(
            &pilot
                .handle(compose(Some("pw"), None, Some(id("secret"))), &mut h.cx)
                .await,
        );
        let during = h.demo.read_with(&h.cx, |demo, cx| demo.secret_text(cx));
        let commit = compose(None, Some(ComposeEnd::Commit), None);
        let done = composed(&pilot.handle(commit, &mut h.cx).await);
        let after = h.demo.read_with(&h.cx, |demo, cx| demo.secret_text(cx));
        (open, during, done, after)
    });
    assert_eq!(open, (true, None, true, true));
    assert_eq!(during, "pw");
    assert_eq!(done, (false, None, true, true));
    assert_eq!(
        after, "pw",
        "the stored preedit is committed, never the mask"
    );
}

fn refusal(outcome: &Outcome) -> (ErrorCode, String) {
    match outcome {
        Outcome::Err(error) => (error.code, error.message.clone()),
        other => panic!("expected an error: {other:?}"),
    }
}

#[test]
fn compose_refuses_bad_arguments_and_an_idle_commit_or_cancel_before_any_input() {
    let (nothing, codes, line) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let nothing = refusal(
            &pilot
                .handle(compose(Some("ni"), None, None), &mut h.cx)
                .await,
        );
        assert!(matches!(
            pilot.handle(click(id("compose")), &mut h.cx).await,
            Outcome::Ok(_)
        ));
        let mut codes = Vec::new();
        for request in [
            compose(None, None, None),
            compose(Some(""), None, None),
            compose(Some(""), Some(ComposeEnd::Commit), None),
            compose(Some("x"), Some(ComposeEnd::Cancel), None),
            compose(Some("x"), Some(ComposeEnd::Deactivate), None),
            compose(None, Some(ComposeEnd::Cancel), Some(id("compose"))),
            compose(None, Some(ComposeEnd::Commit), None),
            compose(None, Some(ComposeEnd::Cancel), None),
        ] {
            codes.push(refusal(&pilot.handle(request, &mut h.cx).await));
        }
        (nothing, codes, probe(&h))
    });
    assert_eq!(nothing.0, ErrorCode::InvalidArgument);
    assert!(
        nothing
            .1
            .contains("nothing focused takes text; click an input first"),
        "{}",
        nothing.1
    );
    assert_eq!(codes.len(), 8);
    assert!(
        codes
            .iter()
            .all(|(code, _)| *code == ErrorCode::InvalidArgument),
        "{codes:?}"
    );
    assert!(
        codes[6..]
            .iter()
            .all(|(_, m)| m.contains("nothing is composing")),
        "{codes:?}"
    );
    assert_eq!(
        line,
        r#"compose text="" marked=false keys=0 seen=active press=none"#
    );
}

#[test]
fn compose_is_refused_while_keys_are_held_or_a_dialog_is_open() {
    let (keys, dialog) = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        assert!(matches!(
            pilot.handle(click(id("name")), &mut h.cx).await,
            Outcome::Ok(_)
        ));
        let hold = |phase| Request::Key {
            keys: "shift".into(),
            settle_ms: 200,
            phase: Some(phase),
        };
        assert!(matches!(
            pilot.handle(hold(KeyPhase::Down), &mut h.cx).await,
            Outcome::Ok(_)
        ));
        let keys = refusal(
            &pilot
                .handle(compose(Some("x"), None, None), &mut h.cx)
                .await,
        );
        assert!(matches!(
            pilot.handle(hold(KeyPhase::Up), &mut h.cx).await,
            Outcome::Ok(_)
        ));
        common::click_id(&mut h, "ask").await;
        let dialog = refusal(
            &pilot
                .handle(compose(Some("x"), None, None), &mut h.cx)
                .await,
        );
        (keys, dialog)
    });
    assert_eq!(keys.0, ErrorCode::InvalidArgument);
    assert!(
        keys.1.contains("keys are held; release them with key"),
        "{}",
        keys.1
    );
    assert_eq!(dialog.0, ErrorCode::Occluded, "{}", dialog.1);
}

#[test]
fn compose_is_refused_while_a_drag_holds_the_button() {
    let refused = with_demo(640., 400., 1.0, |mut h| async move {
        h.demo.update(&mut h.cx, |demo, cx| {
            demo.configure(&["--board".to_string()]);
            cx.notify();
        });
        first_frame(&h).await;
        settled(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        let drag = Request::Drag {
            from: id("handle-1-se"),
            to: Target::Point { x: 300., y: 300. },
            steps: 2,
            button: MouseButton::Left,
            modifiers: Vec::new(),
            hold: true,
            timeout_ms: 1000,
            settle_ms: 200,
        };
        let held = pilot.handle(drag, &mut h.cx).await;
        assert!(
            matches!(held, Outcome::Ok(Reply::Drag { held: true, .. })),
            "{held:?}"
        );
        let refused = refusal(
            &pilot
                .handle(compose(Some("x"), None, None), &mut h.cx)
                .await,
        );
        let release = Request::DragOn {
            to: None,
            steps: 1,
            button: None,
            hold: false,
            timeout_ms: 1000,
            settle_ms: 200,
        };
        assert!(matches!(
            pilot.handle(release, &mut h.cx).await,
            Outcome::Ok(_)
        ));
        refused
    });
    assert_eq!(refused.0, ErrorCode::InvalidArgument);
    assert!(
        refused.1.contains("a button is held; release it with drag"),
        "{}",
        refused.1
    );
}

#[test]
fn a_click_elsewhere_commits_the_preedit_before_its_press() {
    let (line, after) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        composed(
            &pilot
                .handle(compose(Some("ni"), None, Some(id("compose"))), &mut h.cx)
                .await,
        );
        assert!(matches!(
            pilot.handle(click(id("compose-other")), &mut h.cx).await,
            Outcome::Ok(_)
        ));
        let line = probe(&h);
        let after = refusal(
            &pilot
                .handle(compose(None, Some(ComposeEnd::Cancel), None), &mut h.cx)
                .await,
        );
        (line, after)
    });
    assert_eq!(
        line,
        r#"compose text="ni" marked=false keys=0 seen=active press=clean"#
    );
    assert!(
        after.1.contains("nothing is composing"),
        "the click ended it: {}",
        after.1
    );
}

#[test]
fn a_press_that_fails_before_its_input_leaves_the_composition_open() {
    let failed = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        composed(
            &pilot
                .handle(compose(Some("ni"), None, Some(id("compose"))), &mut h.cx)
                .await,
        );
        let press = |target: Target, timeout_ms: u64| Request::Click {
            target,
            button: MouseButton::Left,
            count: 1,
            modifiers: Vec::new(),
            timeout_ms,
            settle_ms: 0,
        };
        let drag = |from: Target, to: Target| Request::Drag {
            from,
            to,
            steps: 2,
            button: MouseButton::Left,
            modifiers: Vec::new(),
            hold: false,
            timeout_ms: 0,
            settle_ms: 0,
        };
        // A retried miss polls several times before it fails, and none of its looks may end it.
        let requests = [
            press(id("nowhere"), 0),
            press(id("nowhere"), 100),
            press(
                Target::IdSuffix {
                    id_suffix: String::new(),
                },
                0,
            ),
            Request::Type {
                text: "x".into(),
                target: Some(id("nowhere")),
                timeout_ms: 0,
                settle_ms: 0,
            },
            drag(id("nowhere"), id("compose-probe")),
            drag(id("compose-other"), id("nowhere")),
            Request::Compose {
                text: Some("ma".into()),
                end: None,
                target: Some(id("nowhere")),
                timeout_ms: 0,
                settle_ms: 0,
            },
        ];
        // Each request starts from the same preedit, so every one is judged on its own.
        let mut failed = Vec::new();
        for request in requests {
            composed(
                &pilot
                    .handle(compose(Some("ni"), None, None), &mut h.cx)
                    .await,
            );
            let code = refusal(&pilot.handle(request, &mut h.cx).await).0;
            settled(&h).await;
            failed.push((code, probe(&h)));
        }
        failed
    });
    use ErrorCode::{ElementNotFound, InvalidArgument};
    let open = r#"compose text="ni" marked=true keys=0 seen=active press=none"#;
    assert_eq!(
        failed,
        [
            (ElementNotFound, open.to_string()),
            (ElementNotFound, open.to_string()),
            (InvalidArgument, open.to_string()),
            (ElementNotFound, open.to_string()),
            (ElementNotFound, open.to_string()),
            (ElementNotFound, open.to_string()),
            (ElementNotFound, open.to_string()),
        ]
    );
}

#[test]
fn keys_untargeted_type_and_drop_are_refused_while_composing() {
    let (refused, line) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        composed(
            &pilot
                .handle(compose(Some("ni"), None, Some(id("compose"))), &mut h.cx)
                .await,
        );
        let mut refused = Vec::new();
        for request in [
            Request::Key {
                keys: "a".into(),
                settle_ms: 0,
                phase: None,
            },
            Request::Key {
                keys: "shift".into(),
                settle_ms: 0,
                phase: Some(KeyPhase::Down),
            },
            typing("x", None),
            Request::Drop {
                target: id("compose"),
                paths: vec!["/x".into()],
                cancel: false,
                timeout_ms: 1000,
                settle_ms: 0,
            },
        ] {
            refused.push(refusal(&pilot.handle(request, &mut h.cx).await));
        }
        let line = probe(&h);
        composed(
            &pilot
                .handle(compose(None, Some(ComposeEnd::Cancel), None), &mut h.cx)
                .await,
        );
        (refused, line)
    });
    for (code, message) in &refused {
        assert_eq!(*code, ErrorCode::InvalidArgument, "{message}");
        assert!(
            message.contains("a composition is open; end it with compose"),
            "{message}"
        );
    }
    assert_eq!(
        line,
        r#"compose text="ni" marked=true keys=0 seen=active press=none"#
    );
}

#[test]
fn a_targeted_type_and_a_drag_press_unmark_first() {
    let (typed, dragged) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        composed(
            &pilot
                .handle(compose(Some("ni"), None, Some(id("compose"))), &mut h.cx)
                .await,
        );
        let retyped = pilot
            .handle(typing("x", Some(id("compose"))), &mut h.cx)
            .await;
        assert!(matches!(retyped, Outcome::Ok(_)), "{retyped:?}");
        let typed = probe(&h);
        composed(
            &pilot
                .handle(compose(Some("ma"), None, None), &mut h.cx)
                .await,
        );
        let drag = Request::Drag {
            from: id("compose-other"),
            to: id("compose-probe"),
            steps: 2,
            button: MouseButton::Left,
            modifiers: Vec::new(),
            hold: false,
            timeout_ms: 1000,
            settle_ms: 500,
        };
        assert!(matches!(
            pilot.handle(drag, &mut h.cx).await,
            Outcome::Ok(_)
        ));
        (typed, probe(&h))
    });
    assert!(
        typed.contains(" marked=false ") && typed.contains("ni") && typed.contains('x'),
        "{typed}"
    );
    assert!(
        dragged.contains(" marked=false ") && dragged.contains("ma"),
        "{dragged}"
    );
    assert!(dragged.ends_with(" press=clean"), "{dragged}");
}

#[test]
fn only_a_press_keys_or_compose_give_the_window_focus_back() {
    let (still, seen_off, keyed, line_keyed, clicked, line_clicked) =
        with_demo(640., 400., 1.0, |mut h| async move {
            open_compose(&mut h).await;
            let pilot = Pilot::new(h.platform.clone());
            let typed = pilot
                .handle(typing("ab", Some(id("compose"))), &mut h.cx)
                .await;
            assert!(matches!(typed, Outcome::Ok(_)), "{typed:?}");
            let deactivate = compose(None, Some(ComposeEnd::Deactivate), None);
            composed(
                &pilot
                    .handle(compose(Some("ni"), None, None), &mut h.cx)
                    .await,
            );
            composed(&pilot.handle(deactivate.clone(), &mut h.cx).await);
            let dir = tempfile::tempdir().unwrap();
            for request in [
                Request::Hover {
                    target: id("compose-other"),
                    timeout_ms: 1000,
                    settle_ms: 200,
                },
                Request::Scroll {
                    target: id("compose"),
                    dx: 0.,
                    dy: 10.,
                    modifiers: Vec::new(),
                    wheel: None,
                    timeout_ms: 1000,
                    settle_ms: 200,
                },
                Request::Tree {
                    within: None,
                    wait_for: None,
                    timeout_ms: 1000,
                    settle_ms: 200,
                },
                Request::Screenshot {
                    target: None,
                    path: dir.path().join("shot.png"),
                },
                Request::Wait {
                    until: WaitUntil::Elapsed(50),
                    timeout_ms: 1000,
                },
                Request::Resize {
                    width: 600.,
                    height: 380.,
                    settle_ms: 200,
                },
            ] {
                let outcome = pilot.handle(request, &mut h.cx).await;
                assert!(matches!(outcome, Outcome::Ok(_)), "{outcome:?}");
            }
            let still = is_active(&mut h);
            let seen_off = probe(&h);
            let key = Request::Key {
                keys: "x".into(),
                settle_ms: 200,
                phase: None,
            };
            assert!(matches!(pilot.handle(key, &mut h.cx).await, Outcome::Ok(_)));
            let keyed = is_active(&mut h);
            let line_keyed = probe(&h);
            composed(
                &pilot
                    .handle(compose(Some("q"), None, None), &mut h.cx)
                    .await,
            );
            composed(&pilot.handle(deactivate, &mut h.cx).await);
            assert!(matches!(
                pilot.handle(click(id("compose-other")), &mut h.cx).await,
                Outcome::Ok(_)
            ));
            let clicked = is_active(&mut h);
            (still, seen_off, keyed, line_keyed, clicked, probe(&h))
        });
    assert!(
        !still,
        "a call that sends no press or key reactivated the window"
    );
    assert_eq!(
        seen_off,
        r#"compose text="ab" marked=false keys=2 seen=inactive press=none"#
    );
    assert!(keyed);
    assert_eq!(
        line_keyed,
        r#"compose text="abx" marked=false keys=3 seen=active press=none"#
    );
    assert!(clicked);
    assert_eq!(
        line_clicked, r#"compose text="abx" marked=false keys=3 seen=active press=clean"#,
        "the click's reactivation reached the app's activation observer"
    );
}

#[test]
fn a_commit_straight_after_deactivate_reactivates_the_window_first() {
    let (gone, done, line, active) = with_demo(640., 400., 1.0, |mut h| async move {
        open_compose(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let open = compose(Some("nihao"), None, Some(id("compose")));
        composed(&pilot.handle(open, &mut h.cx).await);
        let deactivate = compose(None, Some(ComposeEnd::Deactivate), None);
        let gone = composed(&pilot.handle(deactivate, &mut h.cx).await);
        let commit = compose(Some("你好"), Some(ComposeEnd::Commit), None);
        let done = composed(&pilot.handle(commit, &mut h.cx).await);
        (gone, done, probe(&h), is_active(&mut h))
    });
    assert_eq!(gone, (false, None, false, false));
    assert_eq!(done, (false, None, false, true));
    assert!(active);
    assert_eq!(
        line,
        r#"compose text="你好" marked=false keys=0 seen=active press=none"#
    );
}

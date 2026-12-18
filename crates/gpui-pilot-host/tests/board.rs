//! pilot-demo's `--board` canvas: shapes published as GPUI synthetic accessibility leaves,
//! listed and driven by id like registered elements.

mod common;

use std::collections::HashMap;
use std::time::Duration;

use common::{Harness, first_frame, tree_of, with_demo};
use gpui_kit::accesskit::{Node, NodeId, Rect};
use gpui_kit::base::test_support::snapshots;
use gpui_kit::{AppContext as _, Bounds, ElementId, Pixels, Point, point, px};
use gpui_pilot_host::Pilot;
use gpui_pilot_host::{
    click_events, dispatch_events, dispatch_keystrokes, drag_move, drag_press, drag_release,
    hover_events, node_id, parse_keys, settle,
};
use gpui_pilot_protocol::{
    ErrorCode, MouseButton, Node as WireNode, Outcome, Reply, Request, Segment, Target,
};

/// The board's leaves in push order: shapes bottom to top, then their handles.
const LEAVES: [&str; 8] = [
    "shape-1",
    "label-1",
    "shape-2",
    "shape-3",
    "shape-4",
    "handle-1-se",
    "handle-2-se",
    "handle-3-se",
];

/// Switches the demo to the board fixture and waits for it to settle.
async fn open_board(h: &mut Harness) {
    h.demo.update(&mut h.cx, |demo, cx| {
        demo.configure(&["--board".to_string()]);
        cx.notify();
    });
    first_frame(h).await;
    let window = h.pilot_window();
    settle(&h.platform, &window, &h.cx, Duration::from_secs(2)).await;
}

/// The board's registered path and logical bounds.
fn board_of(h: &mut Harness) -> (Vec<ElementId>, Bounds<Pixels>) {
    let wanted = ElementId::Name("board".into());
    h.window
        .update(&mut h.cx, |_, window, _| {
            let board = snapshots(window)
                .into_iter()
                .find(|s| s.path().last() == Some(&wanted))
                .expect("the board is registered");
            (board.path().to_vec(), board.bounds())
        })
        .expect("the demo window is open")
}

/// Clicks `at` (window coordinates) with raw events, bypassing the pilot's resolution.
async fn press_at(h: &mut Harness, at: Point<Pixels>) {
    let events = click_events(
        at,
        gpui_kit::MouseButton::Left,
        1,
        Default::default(),
        Default::default(),
    );
    h.cx.update_window(h.window.into(), |_, window, cx| {
        dispatch_events(window, cx, events)
    })
    .expect("the demo window is open");
    let window = h.pilot_window();
    settle(&h.platform, &window, &h.cx, Duration::from_secs(2)).await;
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.01
}

#[test]
fn the_boards_shapes_are_leaves_of_its_node_in_push_order_at_device_scale() {
    let (origin, leaves) = with_demo(640., 400., 2.0, |mut h| async move {
        open_board(&mut h).await;
        let (path, board) = board_of(&mut h);
        let window = h.pilot_window();
        let tree = tree_of(&h, &window).await;
        let nodes: HashMap<NodeId, &Node> = tree.nodes.iter().map(|(id, n)| (*id, n)).collect();
        let board_node = nodes
            .get(&node_id(&path))
            .expect("the board has an accessibility node");
        let leaves: Vec<(String, usize, Option<Rect>, Option<bool>)> = board_node
            .children()
            .iter()
            .map(|child| {
                let n = nodes.get(child).expect("every child is in the update");
                let author = n.author_id().unwrap_or_default().to_string();
                (author, n.children().len(), n.bounds(), n.is_selected())
            })
            .collect();
        (board.origin, leaves)
    });
    let names: Vec<&str> = leaves.iter().map(|l| l.0.as_str()).collect();
    assert_eq!(names, LEAVES);
    assert!(
        leaves.iter().all(|l| l.1 == 0),
        "synthetic children are leaves"
    );
    let (ox, oy) = (
        f64::from(f32::from(origin.x)),
        f64::from(f32::from(origin.y)),
    );
    let card = leaves[2].2.expect("shape-2 has bounds");
    // Logical (260, 20) 100 x 80 inside the board, doubled at scale 2.
    assert!(
        close(card.x0, (ox + 260.) * 2.) && close(card.y0, (oy + 20.) * 2.),
        "{card:?}"
    );
    assert!(
        close(card.x1, (ox + 360.) * 2.) && close(card.y1, (oy + 100.) * 2.),
        "{card:?}"
    );
    assert_eq!(leaves[0].3, Some(false), "shapes carry their selection");
    assert_eq!(leaves[5].3, None, "handles carry none");
}

#[test]
fn a_raw_press_selects_the_topmost_shape_in_push_order() {
    let picked = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let (_, board) = board_of(&mut h);
        let at = |x: f32, y: f32| point(board.origin.x + px(x), board.origin.y + px(y));
        // (100, 80) is inside both the frame and the label drawn over it.
        press_at(&mut h, at(100., 80.)).await;
        press_at(&mut h, at(310., 60.)).await;
        h.demo.read_with(&h.cx, |d, _| {
            let selected = |id: &str| d.shape(id).expect("a board shape").selected;
            (
                selected("label-1"),
                selected("shape-1"),
                selected("shape-2"),
            )
        })
    });
    assert_eq!(picked, (true, false, true));
}

fn id(text: &str) -> Target {
    Target::Id {
        id: vec![Segment::Str(text.into())],
    }
}

fn click(target: Target, timeout_ms: u64) -> Request {
    Request::Click {
        target,
        button: MouseButton::Left,
        count: 1,
        modifiers: Vec::new(),
        timeout_ms,
        settle_ms: 2000,
    }
}

async fn tree_nodes(pilot: &Pilot, h: &mut Harness) -> Vec<WireNode> {
    let whole = Request::Tree {
        within: None,
        wait_for: None,
        timeout_ms: 0,
        settle_ms: 500,
    };
    match pilot.handle(whole, &mut h.cx).await {
        Outcome::Ok(Reply::Tree { nodes, .. }) => nodes,
        other => panic!("unexpected: {other:?}"),
    }
}

fn own(node: &WireNode) -> Option<&str> {
    match node.path.last() {
        Some(Segment::Str(s)) => Some(s),
        _ => None,
    }
}

fn named<'a>(nodes: &'a [WireNode], name: &str) -> &'a WireNode {
    let found: Vec<_> = nodes.iter().filter(|n| own(n) == Some(name)).collect();
    assert_eq!(found.len(), 1, "expected one `{name}` in the tree");
    found[0]
}

fn selected(h: &Harness, id: &str) -> bool {
    h.demo
        .read_with(&h.cx, |d, _| d.shape(id).expect("a board shape").selected)
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.01
}

#[test]
fn tree_lists_each_shape_under_the_board_with_its_state_and_logical_bounds() {
    let nodes = with_demo(640., 400., 2.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        tree_nodes(&pilot, &mut h).await
    });
    let board = named(&nodes, "board").bounds.clone();
    for leaf in LEAVES {
        let node = named(&nodes, leaf);
        assert_eq!(
            node.path.iter().rev().nth(1),
            Some(&Segment::Str("board".into())),
            "{leaf}: {:?}",
            node.path
        );
        assert!(node.visible, "{leaf}");
    }
    let card = named(&nodes, "shape-2");
    assert_eq!(card.role.as_deref(), Some("Group"));
    assert_eq!(card.name.as_deref(), Some("Card B"));
    assert_eq!(card.selected, Some(false));
    let b = &card.bounds;
    assert!(
        near(b.x, board.x + 260.) && near(b.y, board.y + 20.) && near(b.w, 100.) && near(b.h, 80.),
        "{b:?}"
    );
    let handle = named(&nodes, "handle-2-se");
    assert_eq!(handle.selected, None);
    let hb = &handle.bounds;
    assert!(
        near(hb.x, board.x + 356.) && near(hb.y, board.y + 96.) && near(hb.w, 8.),
        "{hb:?}"
    );
}

#[test]
fn tree_reports_a_shapes_description_only_where_the_app_set_one() {
    let nodes = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        tree_nodes(&pilot, &mut h).await
    });
    assert_eq!(
        named(&nodes, "shape-2").description.as_deref(),
        Some("The second card, with a longer text than its label")
    );
    for leaf in ["shape-1", "shape-3", "handle-2-se"] {
        assert_eq!(named(&nodes, leaf).description, None, "{leaf}");
    }
}

#[test]
fn clicking_a_shape_by_id_toggles_its_selection() {
    let (outcome, chosen, listed) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let outcome = pilot.handle(click(id("shape-2"), 1000), &mut h.cx).await;
        let listed = named(&tree_nodes(&pilot, &mut h).await, "shape-2").selected;
        (outcome, selected(&h, "shape-2"), listed)
    });
    let Outcome::Ok(Reply::Click { clicked, .. }) = outcome else {
        panic!("unexpected: {outcome:?}")
    };
    assert_eq!(own(&clicked), Some("shape-2"));
    assert!(chosen);
    assert_eq!(listed, Some(true));
}

#[test]
fn dragging_a_handle_by_id_grows_its_shape() {
    let (outcome, size, listed) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let board = named(&tree_nodes(&pilot, &mut h).await, "board")
            .bounds
            .clone();
        let drag = Request::Drag {
            from: id("handle-2-se"),
            to: Target::Point {
                x: board.x + 400.,
                y: board.y + 130.,
            },
            steps: 10,
            button: MouseButton::Left,
            modifiers: Vec::new(),
            hold: false,
            timeout_ms: 1000,
            settle_ms: 2000,
        };
        let outcome = pilot.handle(drag, &mut h.cx).await;
        let size = h.demo.read_with(&h.cx, |d, _| {
            let s = d.shape("shape-2").expect("a board shape");
            (s.w, s.h)
        });
        let listed = named(&tree_nodes(&pilot, &mut h).await, "shape-2")
            .bounds
            .clone();
        (outcome, size, listed)
    });
    assert!(
        matches!(outcome, Outcome::Ok(Reply::Drag { .. })),
        "{outcome:?}"
    );
    assert_eq!(size, (140., 110.));
    assert!(near(listed.w, 140.) && near(listed.h, 110.), "{listed:?}");
}

#[test]
fn after_a_pan_a_click_by_id_lands_at_the_new_bounds() {
    let (before, after, chosen, pan) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let before = named(&tree_nodes(&pilot, &mut h).await, "shape-2")
            .bounds
            .clone();
        let panned = pilot.handle(click(id("pan"), 1000), &mut h.cx).await;
        assert!(
            matches!(panned, Outcome::Ok(Reply::Click { .. })),
            "{panned:?}"
        );
        let after = match pilot.handle(click(id("shape-2"), 1000), &mut h.cx).await {
            Outcome::Ok(Reply::Click { clicked, .. }) => clicked.bounds,
            other => panic!("unexpected: {other:?}"),
        };
        let pan = h.demo.read_with(&h.cx, |d, _| d.pan);
        (before, after, selected(&h, "shape-2"), pan)
    });
    assert_eq!(pan, (30., 20.));
    assert!(
        near(after.x, before.x + 30.) && near(after.y, before.y + 20.),
        "{before:?} -> {after:?}"
    );
    assert!(chosen, "the click reached the panned shape");
}

#[test]
fn the_default_demo_lists_each_author_id_button_once() {
    let nodes = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        tree_nodes(&pilot, &mut h).await
    });
    for name in [
        "count", "name", "chip", "dropzone", "ask", "zoom", "files", "viewport",
    ] {
        named(&nodes, name);
    }
}

#[test]
fn a_labelled_kit_button_reports_its_tooltip_as_its_description() {
    let nodes = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        tree_nodes(&pilot, &mut h).await
    });
    // Reported verbatim even where it repeats the name.
    assert_eq!(named(&nodes, "count").description.as_deref(), Some("Count"));
    let send = named(&nodes, "send");
    assert_eq!(send.disabled, Some(true));
    assert_eq!(send.description.as_deref(), Some("Type a name first"));
    // An icon-only Button is named by its tooltip and has no description.
    let about = named(&nodes, "about");
    assert_eq!(
        (about.name.as_deref(), about.description.as_deref()),
        (Some("About"), None)
    );
    // Exactly these rows are described: nothing leaks to a row inside a Button.
    let described: Vec<_> = nodes.iter().filter(|n| n.description.is_some()).collect();
    assert_eq!(described.len(), 2, "{described:#?}");
    let mut described: Vec<_> = described.into_iter().filter_map(own).collect();
    described.sort_unstable();
    assert_eq!(described, ["count", "send"]);
}

#[test]
fn a_disabled_kit_checkbox_and_button_both_read_disabled() {
    let nodes = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        tree_nodes(&pilot, &mut h).await
    });
    // Headless reads the kit's own flag for every role; session sees only the checkbox's.
    let agree = named(&nodes, "agree");
    assert_eq!(
        (agree.role.as_deref(), agree.disabled),
        (Some("CheckBox"), Some(true)),
        "{agree:#?}"
    );
    assert_eq!(named(&nodes, "send").disabled, Some(true));
}

#[test]
fn a_role_target_never_matches_a_description() {
    let outcome = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        let target = Target::Role {
            role: "Button".into(),
            name: "Type a name first".into(),
            nth: None,
        };
        pilot.handle(click(target, 0), &mut h.cx).await
    });
    let Outcome::Err(error) = outcome else {
        panic!("unexpected: {outcome:?}")
    };
    assert_eq!(error.code, ErrorCode::ElementNotFound, "{error:?}");
}

#[test]
fn a_covered_frame_shape_is_clicked_on_its_uncovered_rim() {
    let (outcome, frame, label) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let outcome = pilot.handle(click(id("shape-1"), 1000), &mut h.cx).await;
        (outcome, selected(&h, "shape-1"), selected(&h, "label-1"))
    });
    assert!(
        matches!(outcome, Outcome::Ok(Reply::Click { .. })),
        "{outcome:?}"
    );
    assert!(frame, "the click landed on the frame's rim");
    assert!(
        !label,
        "the label drawn over the frame's centre was not hit"
    );
}

#[test]
fn a_fully_covered_shape_is_occluded_by_the_shape_drawn_over_it() {
    let (outcome, under, over) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let outcome = pilot.handle(click(id("shape-3"), 200), &mut h.cx).await;
        (outcome, selected(&h, "shape-3"), selected(&h, "shape-4"))
    });
    let Outcome::Err(error) = outcome else {
        panic!("expected Occluded: {outcome:?}")
    };
    assert_eq!(error.code, ErrorCode::Occluded);
    assert_eq!(error.hit.as_ref().and_then(own), Some("shape-4"));
    assert!(!under && !over, "no input was sent");
}

/// Dispatches raw `events` in one update and settles.
async fn raw(h: &mut Harness, events: Vec<gpui_kit::PlatformInput>) {
    h.cx.update_window(h.window.into(), |_, window, cx| {
        dispatch_events(window, cx, events)
    })
    .expect("the demo window is open");
    let window = h.pilot_window();
    settle(&h.platform, &window, &h.cx, Duration::from_secs(2)).await;
}

/// Sends `keys` as keystrokes to the focused element and settles.
async fn keys(h: &mut Harness, keys: &str) {
    let keys = parse_keys(keys).expect("valid keys");
    h.cx.update_window(h.window.into(), |_, window, cx| {
        dispatch_keystrokes(window, cx, keys)
    })
    .expect("the demo window is open");
    let window = h.pilot_window();
    settle(&h.platform, &window, &h.cx, Duration::from_secs(2)).await;
}

fn size_and_line(h: &Harness, id: &str) -> ((f32, f32), String) {
    h.demo.read_with(&h.cx, |d, cx| {
        let s = d.shape(id).expect("a board shape");
        ((s.w, s.h), d.state_line(cx))
    })
}

#[test]
fn escape_during_a_handle_drag_restores_the_shape_and_the_release_commits_nothing() {
    let (grown, (size, line)) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let (_, board) = board_of(&mut h);
        let at = |x: f32, y: f32| point(board.origin.x + px(x), board.origin.y + px(y));
        let left = gpui_kit::MouseButton::Left;
        // handle-1-se is centred on shape-1's corner, board (220, 160).
        raw(&mut h, drag_press(at(220., 160.), left, Default::default())).await;
        raw(
            &mut h,
            vec![drag_move(at(300., 200.), left, Default::default())],
        )
        .await;
        let grown = size_and_line(&h, "shape-1").0;
        keys(&mut h, "escape").await;
        raw(
            &mut h,
            drag_release(at(300., 200.), left, Default::default(), Default::default()),
        )
        .await;
        (grown, size_and_line(&h, "shape-1"))
    });
    assert_eq!(grown, (280., 180.), "the resize is live while held");
    assert_eq!(size, (200., 140.), "Escape restores the size");
    assert!(
        line.ends_with(" resized=0 cancelled=1 moved=left keys=escape-down,escape-up move_mods="),
        "{line}"
    );
}

#[test]
fn releasing_a_handle_drag_commits_once_and_a_buttonless_move_reads_none() {
    let ((size, line), before) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let before = size_and_line(&h, "shape-1").1;
        let (_, board) = board_of(&mut h);
        let at = |x: f32, y: f32| point(board.origin.x + px(x), board.origin.y + px(y));
        let left = gpui_kit::MouseButton::Left;
        raw(&mut h, drag_press(at(220., 160.), left, Default::default())).await;
        raw(
            &mut h,
            vec![drag_move(at(300., 200.), left, Default::default())],
        )
        .await;
        raw(
            &mut h,
            drag_release(at(300., 200.), left, Default::default(), Default::default()),
        )
        .await;
        let committed = size_and_line(&h, "shape-1");
        assert!(
            committed
                .1
                .ends_with(" resized=1 cancelled=0 moved=left move_mods="),
            "{}",
            committed.1
        );
        // A second resize whose move carries no button reads as `none`.
        raw(&mut h, drag_press(at(300., 200.), left, Default::default())).await;
        raw(&mut h, hover_events(at(310., 210.), Default::default())).await;
        (size_and_line(&h, "shape-1"), before)
    });
    assert!(
        !before.contains("resized="),
        "no suffix before a resize: {before}"
    );
    assert_eq!(size, (290., 190.));
    assert!(
        line.ends_with(" resized=1 cancelled=0 moved=none move_mods="),
        "{line}"
    );
}

fn held_drag(from: Target, to: Target, hold: bool) -> Request {
    Request::Drag {
        from,
        to,
        steps: 4,
        button: MouseButton::Left,
        modifiers: Vec::new(),
        hold,
        timeout_ms: 1000,
        settle_ms: 1000,
    }
}

fn drag_on(to: Option<Target>, button: Option<MouseButton>, hold: bool) -> Request {
    Request::DragOn {
        to,
        steps: 2,
        button,
        hold,
        timeout_ms: 1000,
        settle_ms: 1000,
    }
}

fn refused_held(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::Err(e)
        if e.code == ErrorCode::InvalidArgument && e.message.contains("a button is held"))
}

#[test]
fn a_held_drag_cancelled_by_escape_leaves_the_shape_and_commits_nothing() {
    let (started, released, line, size) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let board = named(&tree_nodes(&pilot, &mut h).await, "board")
            .bounds
            .clone();
        let to = Target::Point {
            x: board.x + 300.,
            y: board.y + 200.,
        };
        let started = pilot
            .handle(held_drag(id("handle-1-se"), to, true), &mut h.cx)
            .await;
        let key = Request::Key {
            keys: "escape".into(),
            settle_ms: 500,
            phase: None,
        };
        assert!(matches!(pilot.handle(key, &mut h.cx).await, Outcome::Ok(_)));
        let released = pilot.handle(drag_on(None, None, false), &mut h.cx).await;
        let (size, line) = size_and_line(&h, "shape-1");
        (started, released, line, size)
    });
    assert!(
        matches!(started, Outcome::Ok(Reply::Drag { held: true, .. })),
        "{started:?}"
    );
    assert!(
        matches!(&released, Outcome::Ok(Reply::Drag { held: false, from, .. })
            if from.path.last() == Some(&Segment::Str("handle-1-se".into()))),
        "{released:?}"
    );
    assert_eq!(size, (200., 140.));
    assert!(
        line.ends_with(" resized=0 cancelled=1 moved=left keys=escape-down,escape-up move_mods="),
        "{line}"
    );
}

#[test]
fn a_held_drag_continued_and_released_commits_once_with_the_button_on_every_move() {
    let (outcomes, line, size) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let board = named(&tree_nodes(&pilot, &mut h).await, "board")
            .bounds
            .clone();
        let p = |x: f32, y: f32| Target::Point {
            x: board.x + x,
            y: board.y + y,
        };
        let mut outcomes = Vec::new();
        outcomes.push(
            pilot
                .handle(held_drag(id("handle-1-se"), p(250., 170.), true), &mut h.cx)
                .await,
        );
        outcomes.push(
            pilot
                .handle(drag_on(Some(p(280., 190.)), None, true), &mut h.cx)
                .await,
        );
        outcomes.push(
            pilot
                .handle(
                    drag_on(Some(p(300., 200.)), Some(MouseButton::Left), false),
                    &mut h.cx,
                )
                .await,
        );
        let (size, line) = size_and_line(&h, "shape-1");
        (outcomes, line, size)
    });
    let held: Vec<_> = outcomes
        .iter()
        .map(|o| match o {
            Outcome::Ok(Reply::Drag { held, .. }) => *held,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(held, [true, true, false]);
    assert_eq!(size, (280., 180.));
    assert!(
        line.ends_with(" resized=1 cancelled=0 moved=left move_mods="),
        "{line}"
    );
}

#[test]
fn while_held_pointer_requests_are_refused_and_the_hold_survives() {
    let (refusals, idle, mismatch, line) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let idle = pilot.handle(drag_on(None, None, false), &mut h.cx).await;
        let board = named(&tree_nodes(&pilot, &mut h).await, "board")
            .bounds
            .clone();
        let p = Target::Point {
            x: board.x + 300.,
            y: board.y + 200.,
        };
        let started = pilot
            .handle(held_drag(id("handle-1-se"), p.clone(), true), &mut h.cx)
            .await;
        assert!(
            matches!(started, Outcome::Ok(Reply::Drag { held: true, .. })),
            "{started:?}"
        );
        let requests = vec![
            Request::Click {
                target: p.clone(),
                button: MouseButton::Left,
                count: 1,
                modifiers: Vec::new(),
                timeout_ms: 0,
                settle_ms: 0,
            },
            Request::Hover {
                target: p.clone(),
                timeout_ms: 0,
                settle_ms: 0,
            },
            Request::Scroll {
                target: p.clone(),
                dx: 0.,
                dy: 10.,
                modifiers: Vec::new(),
                wheel: None,
                timeout_ms: 0,
                settle_ms: 0,
            },
            Request::Drop {
                target: p.clone(),
                paths: vec!["/x".into()],
                cancel: false,
                timeout_ms: 0,
                settle_ms: 0,
            },
            Request::Resize {
                width: 700.,
                height: 450.,
                settle_ms: 0,
            },
            Request::Type {
                text: "a".into(),
                target: Some(p.clone()),
                timeout_ms: 0,
                settle_ms: 0,
            },
            held_drag(p.clone(), p.clone(), false),
            Request::CloseWindow {
                timeout_ms: 0,
                settle_ms: 0,
            },
        ];
        let mut refusals = Vec::new();
        for request in requests {
            refusals.push(refused_held(&pilot.handle(request, &mut h.cx).await));
        }
        let mismatch = pilot
            .handle(drag_on(None, Some(MouseButton::Right), false), &mut h.cx)
            .await;
        let released = pilot.handle(drag_on(None, None, false), &mut h.cx).await;
        assert!(
            matches!(released, Outcome::Ok(Reply::Drag { held: false, .. })),
            "{released:?}"
        );
        (refusals, idle, mismatch, size_and_line(&h, "shape-1").1)
    });
    assert_eq!(refusals, [true; 8]);
    assert!(
        matches!(&idle, Outcome::Err(e) if e.code == ErrorCode::InvalidArgument
            && e.message.contains("no button is held")),
        "{idle:?}"
    );
    assert!(
        matches!(&mismatch, Outcome::Err(e) if e.code == ErrorCode::InvalidArgument
            && e.message == "the held button is Left, not Right"),
        "{mismatch:?}"
    );
    assert!(
        line.ends_with(" resized=1 cancelled=0 moved=left move_mods="),
        "the refusals sent nothing: {line}"
    );
}

#[test]
fn a_continuation_to_a_missing_target_sends_nothing_and_keeps_the_hold() {
    let (missing, released, line) = with_demo(640., 400., 1.0, |mut h| async move {
        open_board(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let board = named(&tree_nodes(&pilot, &mut h).await, "board")
            .bounds
            .clone();
        let to = Target::Point {
            x: board.x + 300.,
            y: board.y + 200.,
        };
        let started = pilot
            .handle(held_drag(id("handle-1-se"), to, true), &mut h.cx)
            .await;
        assert!(
            matches!(started, Outcome::Ok(Reply::Drag { held: true, .. })),
            "{started:?}"
        );
        let nowhere = Request::DragOn {
            to: Some(id("nope")),
            steps: 2,
            button: None,
            hold: false,
            timeout_ms: 0,
            settle_ms: 0,
        };
        let missing = pilot.handle(nowhere, &mut h.cx).await;
        let released = pilot.handle(drag_on(None, None, false), &mut h.cx).await;
        (missing, released, size_and_line(&h, "shape-1").1)
    });
    assert!(matches!(missing, Outcome::Err(_)), "{missing:?}");
    assert!(
        matches!(released, Outcome::Ok(Reply::Drag { held: false, .. })),
        "{released:?}"
    );
    assert!(
        line.ends_with(" resized=1 cancelled=0 moved=left move_mods="),
        "the failed continuation sent nothing: {line}"
    );
}

#[test]
fn a_drags_two_ends_share_one_timeout() {
    if common::load::timing_skipped("a_drags_two_ends_share_one_timeout") {
        return;
    }
    // The panning shape never holds still, so resolving the drop end spends the whole timeout;
    // a missing source must then fail at once instead of waiting a second timeout.
    let (outcome, took) = with_demo(640., 400., 1.0, |mut h| async move {
        h.demo.update(&mut h.cx, |demo, cx| {
            demo.configure(&["--board-autopan-now".to_string()]);
            cx.notify();
        });
        first_frame(&h).await;
        let pilot = Pilot::new(h.platform.clone());
        let started = std::time::Instant::now();
        let outcome = pilot
            .handle(held_drag(id("nope"), id("shape-2"), false), &mut h.cx)
            .await;
        (outcome, started.elapsed())
    });
    assert!(
        matches!(&outcome, Outcome::Err(e)
            if e.code == ErrorCode::ElementNotFound && e.message.contains("nope")),
        "{outcome:?}"
    );
    assert!(
        took < Duration::from_millis(1800),
        "a 1000 ms drag took {took:?}; {}",
        common::load::report()
    );
}

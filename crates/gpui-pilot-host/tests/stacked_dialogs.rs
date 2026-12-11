//! Two kit dialogs stacked in the window's dialog layer: a point inside the upper one hits it,
//! not the dialog below, although both dialogs' hosts fill the window.

mod common;

use std::time::Duration;

use common::{Harness, first_frame, with_demo};
use gpui_kit::ElementId;
use gpui_kit::{Bounds, Pixels};
use gpui_pilot_host::{Pilot, observe, segment_of, settle};
use gpui_pilot_protocol::{MouseButton, Outcome, Reply, Request, Segment, Target};

fn click(target: Target) -> Request {
    Request::Click {
        target,
        button: MouseButton::Left,
        count: 1,
        modifiers: Vec::new(),
        timeout_ms: 1000,
        settle_ms: 1000,
    }
}

fn suffix(id: &str) -> Target {
    Target::IdSuffix {
        id_suffix: id.into(),
    }
}

fn at(bounds: Bounds<Pixels>) -> Target {
    let centre = bounds.center();
    Target::Point {
        x: f32::from(centre.x),
        y: f32::from(centre.y),
    }
}

/// The dialog instance a path lies in, from its `dialog-instance-<n>` segment.
fn instance(texts: impl IntoIterator<Item = String>) -> Option<u64> {
    texts
        .into_iter()
        .find_map(|t| t.strip_prefix("dialog-instance-")?.parse().ok())
}

/// Opens Dialog A, then Dialog B over it from A's button, with `--stacked-dialogs <mode>`.
/// Returns B's instance number and the bounds of B's close button and its `dlg-b-mark`.
async fn open_both(
    h: &mut Harness,
    pilot: &Pilot,
    mode: &str,
) -> (u64, Bounds<Pixels>, Bounds<Pixels>) {
    first_frame(h).await;
    h.demo.update(&mut h.cx, |demo, cx| {
        demo.configure(&["--stacked-dialogs".to_string(), mode.to_string()]);
        cx.notify();
    });
    let window = h.pilot_window();
    assert!(
        settle(&h.platform, &window, &h.cx, Duration::from_secs(2))
            .await
            .settled
    );
    for id in ["dlg-open-a", "dlg-open-b"] {
        let opened = pilot.handle(click(suffix(id)), &mut h.cx).await;
        assert!(
            matches!(opened, Outcome::Ok(Reply::Click { .. })),
            "{opened:?}"
        );
    }
    h.window
        .update(&mut h.cx, |_, window, _| {
            let observed = observe(window);
            // The deepest element under a segment `own` in each dialog instance.
            let in_dialog = |own: &str| {
                let mut found: Vec<(u64, usize, Bounds<Pixels>)> = Vec::new();
                for o in &observed {
                    let texts: Vec<String> = o.path.iter().map(segment_text).collect();
                    let Some(n) = instance(texts.iter().cloned()) else {
                        continue;
                    };
                    if !texts.iter().any(|t| t == own) {
                        continue;
                    }
                    match found.iter_mut().find(|(m, _, _)| *m == n) {
                        Some(seen) if seen.1 >= texts.len() => {}
                        Some(seen) => *seen = (n, texts.len(), o.bounds),
                        None => found.push((n, texts.len(), o.bounds)),
                    }
                }
                found.sort_by_key(|(n, _, _)| *n);
                found
                    .into_iter()
                    .map(|(n, _, b)| (n, b))
                    .collect::<Vec<_>>()
            };
            let closes = in_dialog("dialog-close");
            assert_eq!(
                closes.len(),
                2,
                "both dialogs show a close button: {closes:?}"
            );
            let (b, close) = closes[1];
            let marks = in_dialog("dlg-b-mark");
            assert_eq!(marks.len(), 1, "{marks:?}");
            assert_eq!(marks[0].0, b, "dlg-b-mark lies in the upper dialog");
            (b, close, marks[0].1)
        })
        .expect("the demo window is open")
}

fn segment_text(id: &ElementId) -> String {
    texts(&[segment_of(id)]).remove(0)
}

fn texts(path: &[Segment]) -> Vec<String> {
    path.iter()
        .map(|s| match s {
            Segment::Str(t) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect()
}

fn upper_dialog_point_hits(mode: &'static str) {
    let (b, mark_hit, close_hit, b_clicks) = with_demo(800., 700., 1.0, move |mut h| async move {
        let pilot = Pilot::new(h.platform.clone());
        let (b, close, mark) = open_both(&mut h, &pilot, mode).await;
        let mark_hit = pilot.handle(click(at(mark)), &mut h.cx).await;
        let b_clicks = h.demo.read_with(&h.cx, |d, _| d.dlg_b_clicks);
        let close_hit = pilot.handle(click(at(close)), &mut h.cx).await;
        (b, mark_hit, close_hit, b_clicks)
    });
    let Outcome::Ok(Reply::Click { hit, .. }) = mark_hit else {
        panic!("{mark_hit:?}");
    };
    let path = texts(&hit.path);
    assert_eq!(
        path.last().map(String::as_str),
        Some("dlg-b-mark"),
        "{path:?}"
    );
    assert_eq!(b_clicks, 1, "the click reached B's button");
    let Outcome::Ok(Reply::Click { hit, .. }) = close_hit else {
        panic!("{close_hit:?}");
    };
    let path = texts(&hit.path);
    assert_eq!(instance(path.iter().cloned()), Some(b), "{path:?}");
    assert!(path.iter().any(|s| s == "dialog-close"), "{path:?}");
}

#[test]
fn a_point_in_a_dialog_opened_through_defer_hits_it_not_the_dialog_below() {
    upper_dialog_point_hits("defer");
}

#[test]
fn a_point_in_a_dialog_opened_directly_hits_it_not_the_dialog_below() {
    upper_dialog_point_hits("direct");
}

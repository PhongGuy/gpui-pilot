//! A plain kit Select inside a kit Dialog clicked by point: its synthetic rows lie outside the
//! dialog's path but are drawn above it, so the reply's hit names the row under the point.

mod common;

use std::time::Duration;

use common::{first_frame, with_demo};
use gpui_pilot_host::{Pilot, settle};
use gpui_pilot_protocol::{MouseButton, Outcome, Reply, Request, Segment, Target};

fn click(target: Target) -> Request {
    Request::Click {
        target,
        button: MouseButton::Left,
        count: 1,
        modifiers: Vec::new(),
        timeout_ms: 1000,
        settle_ms: 2000,
    }
}

fn suffix(id: &str) -> Target {
    Target::IdSuffix {
        id_suffix: id.into(),
    }
}

#[test]
fn a_plain_selects_row_in_a_dialog_clicked_by_point_is_the_hit() {
    let (row, clicked, chosen) = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        h.demo.update(&mut h.cx, |demo, cx| {
            demo.configure(&["--select-in-dialog".to_string()]);
            cx.notify();
        });
        let window = h.pilot_window();
        assert!(
            settle(&h.platform, &window, &h.cx, Duration::from_secs(2))
                .await
                .settled
        );
        let pilot = Pilot::new(h.platform.clone());
        for id in ["sid-open", "sid-select"] {
            let opened = pilot.handle(click(suffix(id)), &mut h.cx).await;
            assert!(
                matches!(opened, Outcome::Ok(Reply::Click { .. })),
                "{id}: {opened:?}"
            );
        }
        // The second row's bounds as the agent would read them from `tree`.
        let listed = pilot
            .handle(
                Request::Tree {
                    within: None,
                    wait_for: None,
                    timeout_ms: 1000,
                    settle_ms: 0,
                },
                &mut h.cx,
            )
            .await;
        let Outcome::Ok(Reply::Tree { nodes, .. }) = listed else {
            panic!("tree: {listed:?}");
        };
        let row = nodes
            .into_iter()
            .find(|n| n.path.last() == Some(&Segment::Str("a11y-listitem-2".into())))
            .expect("the second row is listed");
        let b = &row.bounds;
        let at = Target::Point {
            x: b.x + b.w / 2.,
            y: b.y + b.h / 2.,
        };
        let clicked = pilot.handle(click(at), &mut h.cx).await;
        let chosen = h.demo.read_with(&h.cx, |d, cx| {
            d.dialog_select.read(cx).selected_value().cloned()
        });
        (row, clicked, chosen)
    });
    let Outcome::Ok(Reply::Click { hit, .. }) = clicked else {
        panic!("click: {clicked:?}");
    };
    assert!(
        hit.path.starts_with(&row.path),
        "the hit {:?} is not the row {:?}",
        hit.path,
        row.path
    );
    assert_eq!(chosen.as_deref(), Some("green"));
}

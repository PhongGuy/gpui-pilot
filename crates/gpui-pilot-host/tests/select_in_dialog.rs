//! A plain kit Select inside a kit Dialog: its synthetic rows lie outside the dialog's path
//! but are drawn above it, so a row clicked by id is not occluded by the dialog.

mod common;

use std::time::Duration;

use common::{first_frame, tree_of, with_demo};
use gpui_kit::{Bounds, Role, point, px};
use gpui_pilot_host::{Layering, Pilot, a11y_only, observe, segment_of, settle};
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

fn text(segment: &Segment) -> String {
    match segment {
        Segment::Str(t) => t.clone(),
        other => format!("{other:?}"),
    }
}

#[test]
fn a_plain_selects_row_in_a_dialog_is_clicked_by_id() {
    let (rows, dialog, clicked, chosen) = with_demo(640., 400., 1.0, |mut h| async move {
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
        // The rows' paths and ranks against the dialog host's, from one accessibility tree.
        let tree = tree_of(&h, &window).await;
        let layering = Layering::from_update(&tree);
        let (rows, dialog) = h
            .window
            .update(&mut h.cx, |_, gpui_window, _| {
                let mut observed = observe(gpui_window);
                layering.assign(&mut observed);
                let area = Bounds::new(point(px(0.), px(0.)), gpui_window.viewport_size());
                let rows: Vec<_> = a11y_only(
                    &tree,
                    &layering,
                    &observed,
                    gpui_window.scale_factor(),
                    area,
                )
                .into_iter()
                .map(|r| {
                    let path: Vec<String> = r.path.iter().map(|s| text(&segment_of(s))).collect();
                    (path, r.layer.map(|l| l.rank))
                })
                .collect();
                let dialog = observed
                    .iter()
                    .find(|o| o.role == Some(Role::Dialog))
                    .map(|o| {
                        let path: Vec<String> =
                            o.path.iter().map(|s| text(&segment_of(s))).collect();
                        (path, o.layer.map(|l| l.rank))
                    })
                    .expect("the dialog host is observed");
                (rows, dialog)
            })
            .expect("the demo window is open");
        window.set_a11y_active(false);
        let row = Target::Id {
            id: vec![Segment::Str("a11y-listitem-2".into())],
        };
        let clicked = pilot.handle(click(row), &mut h.cx).await;
        let chosen = h.demo.read_with(&h.cx, |d, cx| {
            d.dialog_select.read(cx).selected_value().cloned()
        });
        (rows, dialog, clicked, chosen)
    });
    assert_eq!(rows.len(), 3, "{rows:#?}");
    let (dialog_path, dialog_rank) = dialog;
    let dialog_rank = dialog_rank.expect("the dialog host is ranked");
    for (path, rank) in &rows {
        assert!(
            rank.is_some_and(|r| r > dialog_rank),
            "row {path:?} ranks {rank:?}, the dialog {dialog_rank}"
        );
        assert!(
            !path.starts_with(&dialog_path),
            "row {path:?} lies in the dialog {dialog_path:?}"
        );
    }
    assert!(
        matches!(clicked, Outcome::Ok(Reply::Click { .. })),
        "{clicked:?}"
    );
    assert_eq!(chosen.as_deref(), Some("green"));
}

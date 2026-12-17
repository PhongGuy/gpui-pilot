//! A plain kit Select inside a kit Dialog: its rows, registered by the kit with their names,
//! lie inside the dialog's path and are ranked above the dialog host, so a row clicked by role
//! and name is not occluded by it.

mod common;

use std::time::Duration;

use common::{first_frame, tree_of, with_demo};
use gpui_kit::Role;
use gpui_pilot_host::{Layering, Pilot, observe, segment_of, settle};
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
fn a_plain_selects_row_in_a_dialog_is_clicked_by_role_and_name() {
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
                // A row whose node id GPUI's tree does not carry would get no rank and fall
                // back to the no-rank occlusion rule, so every row must be ranked.
                let rows: Vec<_> = observed
                    .iter()
                    .filter(|o| o.role == Some(Role::ListItem))
                    .map(|o| {
                        let path: Vec<String> =
                            o.path.iter().map(|s| text(&segment_of(s))).collect();
                        (path, o.label.clone(), o.layer.map(|l| l.rank))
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
        let row = Target::Role {
            role: "ListItem".into(),
            name: "green".into(),
            nth: None,
        };
        let clicked = pilot.handle(click(row), &mut h.cx).await;
        let chosen = h.demo.read_with(&h.cx, |d, cx| {
            d.dialog_select.read(cx).selected_value().cloned()
        });
        (rows, dialog, clicked, chosen)
    });
    // `observe` returns snapshots unordered (a `tree` reply is in reading order), so compare
    // the names as a set.
    let mut names: Vec<_> = rows.iter().map(|(_, name, _)| name.as_deref()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [Some("blue"), Some("green"), Some("red")],
        "{rows:#?}"
    );
    let (dialog_path, dialog_rank) = dialog;
    let dialog_rank = dialog_rank.expect("the dialog host is ranked");
    for (path, _, rank) in &rows {
        let rank = rank.unwrap_or_else(|| panic!("row {path:?} has no rank"));
        assert!(
            rank > dialog_rank,
            "row {path:?} ranks {rank}, the dialog {dialog_rank} at {dialog_path:?}"
        );
        assert!(
            path.starts_with(&dialog_path),
            "row {path:?} lies outside the dialog {dialog_path:?}"
        );
    }
    assert!(
        matches!(clicked, Outcome::Ok(Reply::Click { .. })),
        "{clicked:?}"
    );
    assert_eq!(chosen.as_deref(), Some("green"));
}

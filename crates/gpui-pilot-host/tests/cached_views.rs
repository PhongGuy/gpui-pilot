//! A point hit inside a cached view drawn over an earlier registered sibling, on a window whose
//! root re-rendered while the view's cache key held. A reused cached view pushes no a11y nodes,
//! inherits its parent's rank and loses to the sibling; the forced frame's refresh gives it nodes.

mod common;

use std::time::Duration;

use common::{first_frame, with_demo};
use gpui_pilot_host::{Pilot, settle};
use gpui_pilot_protocol::{MouseButton, Outcome, Reply, Request, Segment, Target, WaitUntil};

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

fn button(name: &str) -> Target {
    Target::Role {
        role: "button".into(),
        name: name.into(),
        nth: None,
    }
}

#[test]
fn a_point_in_a_reused_cached_view_hits_its_element_over_an_earlier_sibling() {
    let (hit, clicks) = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        h.demo.update(&mut h.cx, |demo, cx| {
            demo.configure(&["--cached-views".to_string(), "always".to_string()]);
            cx.notify();
        });
        let window = h.pilot_window();
        assert!(
            settle(&h.platform, &window, &h.cx, Duration::from_secs(2))
                .await
                .settled
        );
        let pilot = Pilot::new(h.platform.clone());

        // The click redraws only the root 200 ms later, a frame that reuses the cached child.
        let redraw = pilot.handle(click(button("Redraws 0")), &mut h.cx).await;
        assert!(
            matches!(redraw, Outcome::Ok(Reply::Click { .. })),
            "{redraw:?}"
        );
        let waited = Request::Wait {
            until: WaitUntil::Visible(button("Redraws 1")),
            timeout_ms: 2000,
        };
        let waited = pilot.handle(waited, &mut h.cx).await;
        assert!(
            matches!(waited, Outcome::Ok(Reply::Wait { .. })),
            "{waited:?}"
        );

        let tree = Request::Tree {
            within: None,
            wait_for: None,
            timeout_ms: 0,
            settle_ms: 0,
        };
        let Outcome::Ok(Reply::Tree { nodes, .. }) = pilot.handle(tree, &mut h.cx).await else {
            panic!("tree failed");
        };
        let cached = nodes
            .iter()
            .find(|n| n.name.as_deref() == Some("Cached"))
            .unwrap_or_else(|| panic!("no Cached button in {nodes:?}"));
        let b = &cached.bounds;
        let at = Target::Point {
            x: b.x + b.w / 2.,
            y: b.y + b.h / 2.,
        };
        let outcome = pilot.handle(click(at), &mut h.cx).await;
        let Outcome::Ok(Reply::Click { hit, .. }) = outcome else {
            panic!("{outcome:?}");
        };
        (hit, h.demo.read_with(&h.cx, |d, _| d.clicks))
    });
    assert_eq!(
        hit.path.last(),
        Some(&Segment::Str("cached".into())),
        "the hit is the Cached button, not the backdrop under it: {:?}",
        hit.path
    );
    assert_eq!(
        clicks, 1,
        "the click reached the Cached button through the backdrop"
    );
}

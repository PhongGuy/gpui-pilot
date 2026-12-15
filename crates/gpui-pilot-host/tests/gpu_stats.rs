//! What the renderer's GPU stats measure, on pilot-demo's `--quads` fixture. Counts are read
//! as differences between two scenes of one window, since the window draws more than the quads.

mod common;

use std::time::Duration;

use common::{Harness, first_frame, load, with_demo};
use gpui_kit::{AppContext as _, GpuStatsUnsupported};
use gpui_pilot_host::settle;
use pilot_demo::{QUAD_H, QUAD_W, QuadFill, Quads};

/// Device pixels one quad covers at scale 1.
const AREA: u64 = (QUAD_W * QUAD_H) as u64;

fn opaque(count: usize) -> Quads {
    Quads {
        fill: QuadFill::Opaque,
        count,
    }
}

fn translucent(count: usize) -> Quads {
    Quads {
        fill: QuadFill::Translucent,
        count,
    }
}

/// How a test reads counts: exact deltas, or (on CI's untested Mesa) positive and growing.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Strictness {
    Exact,
    Loose,
}

fn strictness(test: &str) -> Strictness {
    if load::gpu_stats_optional(test) {
        Strictness::Loose
    } else {
        Strictness::Exact
    }
}

/// Shows `quads` and waits for it to settle; settle reads its frames back, which the renderer
/// never measures.
async fn show(h: &mut Harness, quads: Quads) {
    h.demo.update(&mut h.cx, |demo, cx| {
        demo.quads = Some(quads);
        cx.notify();
    });
    let window = h.pilot_window();
    let shown = settle(&h.platform, &window, &h.cx, Duration::from_secs(5)).await;
    assert!(shown.settled, "{quads:?} settles");
}

/// Forces `n` redraws of the current scene, one refresh every `gap_ms`; with no tick watcher
/// each is a lazy `render_scene`.
async fn redraw(h: &Harness, n: usize, gap_ms: u64) {
    // `update_window` takes the context mutably; a clone shares the same app.
    let mut cx = h.cx.clone();
    for _ in 0..n {
        cx.update_window(h.window.into(), |_, window, _| window.refresh())
            .expect("the demo window is open");
        h.cx.background_executor()
            .timer(Duration::from_millis(gap_ms))
            .await;
    }
}

/// The fragment count of a lazy frame of `quads`; `None` when the adapter reports no
/// pipeline statistics. Every lazy frame of one static scene must count the same.
async fn fragments_of(h: &mut Harness, quads: Quads) -> Option<u64> {
    show(h, quads).await;
    let window = h.pilot_window();
    // Whatever was rendered lazily before belongs to another scene.
    let _ = window.take_gpu_stats();
    redraw(h, 3, 50).await;
    let stats = match window.take_gpu_stats() {
        Ok(stats) => stats,
        Err(error) if error.is::<GpuStatsUnsupported>() => return None,
        Err(error) => panic!("taking GPU stats failed: {error:#}"),
    };
    let counts = stats.fragment_shader_invocations;
    assert!(
        !(counts.is_empty() && stats.frame_times.is_empty()),
        "no lazy frame of {quads:?} was rendered"
    );
    assert!(
        counts.windows(2).all(|w| w[0] == w[1]),
        "{quads:?}: {counts:?}"
    );
    counts.last().copied()
}

/// Measures each load in turn in one pilot-demo at 640x400 and `scale`.
fn measure(scale: f32, loads: Vec<Quads>) -> Option<Vec<u64>> {
    with_demo(640., 400., scale, move |mut h| async move {
        first_frame(&h).await;
        let mut counts = Vec::new();
        for quads in loads {
            counts.push(fragments_of(&mut h, quads).await?);
        }
        Some(counts)
    })
}

/// The counts and how to read them; `None` (a pass) for an adapter without statistics,
/// which only the relaxed gate allows. Present counts are always positive: the background
/// alone covers the window.
fn require(test: &str, measured: Option<Vec<u64>>) -> Option<(Vec<u64>, Strictness)> {
    let strictness = strictness(test);
    let Some(counts) = measured else {
        assert_eq!(
            strictness,
            Strictness::Loose,
            "{test}: this adapter reports no pipeline statistics; only CI may allow that"
        );
        return None;
    };
    assert!(counts.iter().all(|&n| n > 0), "{test}: {counts:?}");
    Some((counts, strictness))
}

#[test]
fn each_translucent_quad_adds_its_whole_clipped_area() {
    let test = "each_translucent_quad_adds_its_whole_clipped_area";
    let loads = vec![translucent(0), translucent(4), translucent(200)];
    let Some((f, strictness)) = require(test, measure(1.0, loads)) else {
        return;
    };
    if strictness == Strictness::Loose {
        assert!(f[0] < f[1] && f[1] < f[2], "{f:?}");
        return;
    }
    assert_eq!(f[1], f[0] + 4 * AREA, "{f:?}");
    // 200 quads cover the 10 by 10 grid twice: translucent layers count again.
    assert_eq!(f[2], f[0] + 200 * AREA, "{f:?}");
}

#[test]
fn opaque_quads_over_the_opaque_background_add_nothing() {
    let test = "opaque_quads_over_the_opaque_background_add_nothing";
    let loads = vec![opaque(0), opaque(4), opaque(100), opaque(300)];
    let Some((f, strictness)) = require(test, measure(1.0, loads)) else {
        return;
    };
    if strictness == Strictness::Loose {
        // A late-Z driver would count every opaque layer: counts may only grow.
        assert!(f.windows(2).all(|w| w[0] <= w[1]), "{f:?}");
        return;
    }
    // Opaque quads are depth-tested front to back: a quad over the opaque background hides
    // the background's pixels instead of adding its own, and stacks count once.
    assert_eq!(f, [f[0]; 4], "{f:?}");
}

#[test]
fn fragments_count_device_pixels_at_the_launch_scale() {
    let test = "fragments_count_device_pixels_at_the_launch_scale";
    let loads = vec![translucent(0), translucent(4)];
    let Some((f, strictness)) = require(test, measure(2.0, loads)) else {
        return;
    };
    match strictness {
        Strictness::Loose => assert!(f[0] < f[1], "{f:?}"),
        Strictness::Exact => assert_eq!(f[1], f[0] + 4 * AREA * 4, "{f:?}"),
    }
}

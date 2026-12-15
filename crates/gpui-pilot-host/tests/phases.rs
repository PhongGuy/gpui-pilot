//! GPUI's draw phases in headless recordings. GPUI's trace switch and frame ring are process
//! statics and window ids repeat across the apps these tests run side by side, so every test
//! holds `serial()`.

mod common;

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use common::{Harness, first_frame, with_demo};
use gpui_kit::{AppContext as _, QuitMode, set_trace_enabled, trace_enabled};
use gpui_pilot_host::{Pilot, dispatch_keystrokes, parse_keys, settle};
use gpui_pilot_protocol::FrameReport;
use gpui_pilot_protocol::{FrameCost, Outcome, Reply, Request, Target, Wheel};
use pilot_demo::SlowPhase;

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn idle(h: &Harness, ms: u64) {
    h.cx.background_executor()
        .timer(Duration::from_millis(ms))
        .await;
}

async fn show_list(h: &mut Harness) {
    first_frame(h).await;
    h.demo.update(&mut h.cx, |demo, cx| {
        demo.list = true;
        cx.notify();
    });
    let window = h.pilot_window();
    let shown = settle(&h.platform, &window, &h.cx, Duration::from_secs(5)).await;
    assert!(shown.settled, "the list settles");
}

async fn start(h: &mut Harness, pilot: &Pilot) {
    let started = pilot
        .handle(
            Request::FramesStart {
                idle_ms: 100,
                a11y: false,
            },
            &mut h.cx,
        )
        .await;
    assert!(
        matches!(started, Outcome::Ok(Reply::FramesStarted { .. })),
        "{started:?}"
    );
}

/// Ends the recording on the window itself, so the test reads each frame's cost.
fn stop_costs(h: &Harness) -> Vec<Option<FrameCost>> {
    h.pilot_window()
        .stop_recording()
        .expect("a recording")
        .frame_costs()
}

fn notches(n: i32) -> Request {
    Request::Scroll {
        target: Target::Point { x: 320., y: 200. },
        dx: 0.,
        dy: 0.,
        modifiers: Vec::new(),
        wheel: Some(Wheel::new(0, n, 17)),
        timeout_ms: 1000,
        settle_ms: 0,
    }
}

#[test]
fn a_key_draw_the_next_tick_only_presents_carries_no_phases() {
    let _serial = serial();
    let costs = with_demo(640., 400., 1.0, |mut h| async move {
        show_list(&mut h).await;
        // Let GPUI's present sustain after the list's own input run out.
        idle(&h, 1200).await;
        let pilot = Pilot::new(h.platform.clone());
        start(&mut h, &pilot).await;
        // A dirty window draws on key dispatch without presenting; an unbound key dirties
        // nothing more, so the next tick only presents that earlier draw.
        let keys = parse_keys("f19").unwrap();
        h.cx.update_window(h.window.into(), |_, window, cx| {
            window.refresh();
            dispatch_keystrokes(window, cx, keys);
        })
        .unwrap();
        idle(&h, 300).await;
        stop_costs(&h)
    });
    assert!(!costs.is_empty(), "the key's draw was presented");
    assert!(
        costs.iter().all(|c| c.is_some_and(|c| c.phases.is_none())),
        "{costs:?}"
    );
}

#[test]
fn each_phased_frame_fits_its_work_and_a_second_recording_has_phases_from_frame_one() {
    let _serial = serial();
    let recordings = with_demo(640., 400., 1.0, |mut h| async move {
        show_list(&mut h).await;
        let pilot = Pilot::new(h.platform.clone());
        let mut recordings = Vec::new();
        for _ in 0..2 {
            idle(&h, 1200).await;
            start(&mut h, &pilot).await;
            let done = pilot.handle(notches(20), &mut h.cx).await;
            assert!(matches!(done, Outcome::Ok(_)), "{done:?}");
            recordings.push(stop_costs(&h));
        }
        recordings
    });
    for costs in &recordings {
        let phased: Vec<FrameCost> = costs
            .iter()
            .flatten()
            .filter(|c| c.phases.is_some())
            .copied()
            .collect();
        assert!(
            phased.len() >= 10,
            "{} of {} frames carry phases",
            phased.len(),
            costs.len()
        );
        for cost in &phased {
            let p = cost.phases.unwrap();
            assert!(
                p.request_layout + p.prepaint + p.paint <= cost.work,
                "{cost:?}"
            );
        }
    }
    // A collector kept from the first recording would skip about as many draws as that
    // recording pushed events (two per frame, so 20 or more); a stray present-only frame
    // ahead of the first notch's draw may shift the first phased frame by one or two.
    let first_phased = recordings[1]
        .iter()
        .position(|c| c.is_some_and(|c| c.phases.is_some()));
    assert!(
        first_phased.is_some_and(|at| at < 3),
        "the second recording's first phased frame is at {first_phased:?}: {:?}",
        recordings[1]
    );
}

#[test]
fn stop_and_close_leave_trace_as_start_found_it() {
    let _serial = serial();
    let states = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        // Removing the last window would otherwise quit the test's app.
        h.cx.update(|cx| cx.set_quit_mode(QuitMode::Explicit));
        let pilot = Pilot::new(h.platform.clone());
        let before = trace_enabled();
        start(&mut h, &pilot).await;
        let during = trace_enabled();
        let stopped = pilot.handle(Request::FramesStop, &mut h.cx).await;
        assert!(
            matches!(stopped, Outcome::Ok(Reply::Frames(_))),
            "{stopped:?}"
        );
        let after_stop = trace_enabled();

        // An app that traces on its own keeps its trace across a recording.
        set_trace_enabled(true);
        start(&mut h, &pilot).await;
        let stopped = pilot.handle(Request::FramesStop, &mut h.cx).await;
        assert!(
            matches!(stopped, Outcome::Ok(Reply::Frames(_))),
            "{stopped:?}"
        );
        let app_owned = trace_enabled();
        set_trace_enabled(false);

        // Closing the window mid-recording ends the trace the recording began.
        start(&mut h, &pilot).await;
        let close = Request::CloseWindow {
            timeout_ms: 1000,
            settle_ms: 2000,
        };
        let closed = pilot.handle(close, &mut h.cx).await;
        assert!(
            matches!(closed, Outcome::Ok(Reply::CloseWindow { closed: true, .. })),
            "{closed:?}"
        );
        pilot.finish_window_close(&mut h.cx);
        (before, during, after_stop, app_owned, trace_enabled())
    });
    assert_eq!(states, (false, true, false, true, false));
}

#[test]
fn a_window_the_app_removes_mid_recording_ends_its_trace() {
    let _serial = serial();
    let states = with_demo(640., 400., 1.0, |mut h| async move {
        first_frame(&h).await;
        h.cx.update(|cx| cx.set_quit_mode(QuitMode::Explicit));
        let pilot = Pilot::new(h.platform.clone());
        start(&mut h, &pilot).await;
        let during = trace_enabled();
        h.cx.update_window(h.window.into(), |_, window, _| window.remove_window())
            .unwrap();
        idle(&h, 50).await;
        (during, trace_enabled())
    });
    assert_eq!(states, (true, false));
}

const SLOW_MS: u64 = 25;

/// Scrolls the list with the demo sleeping `SLOW_MS` in `phase` on every draw.
fn slow_phase_report(phase: SlowPhase) -> FrameReport {
    with_demo(640., 400., 1.0, move |mut h| async move {
        show_list(&mut h).await;
        h.demo.update(&mut h.cx, |demo, cx| {
            demo.slow_phase = Some((phase, Duration::from_millis(SLOW_MS)));
            cx.notify();
        });
        let window = h.pilot_window();
        let slowed = settle(&h.platform, &window, &h.cx, Duration::from_secs(5)).await;
        assert!(slowed.settled, "the slowed list settles");
        let pilot = Pilot::new(h.platform.clone());
        start(&mut h, &pilot).await;
        let done = pilot.handle(notches(10), &mut h.cx).await;
        assert!(matches!(done, Outcome::Ok(_)), "{done:?}");
        match pilot.handle(Request::FramesStop, &mut h.cx).await {
            Outcome::Ok(Reply::Frames(report)) => report,
            other => panic!("expected a frames reply: {other:?}"),
        }
    })
}

/// The slowed phase's median reaches `SLOW_MS`, the other two stay under it, and no phase's
/// median passes `work`'s.
fn assert_slow_phase_shows(test: &str, phase: SlowPhase) {
    if common::load::timing_skipped(test) {
        return;
    }
    let _serial = serial();
    let report = slow_phase_report(phase);
    let load = common::load::report();
    let phases = report.phases.as_ref().expect("phases");
    let work = report.work.as_ref().expect("work");
    let (named, others) = match phase {
        SlowPhase::Render => (&phases.request_layout, [&phases.prepaint, &phases.paint]),
        SlowPhase::Prepaint => (&phases.prepaint, [&phases.request_layout, &phases.paint]),
        SlowPhase::Paint => (&phases.paint, [&phases.request_layout, &phases.prepaint]),
    };
    let slow = SLOW_MS as f64;
    assert!(named.median_ms >= slow, "{phase:?}: {phases:?}; {load}");
    for other in others {
        assert!(other.median_ms < slow, "{phase:?}: {phases:?}; {load}");
    }
    for spread in [&phases.request_layout, &phases.prepaint, &phases.paint] {
        assert!(
            spread.median_ms <= work.median_ms,
            "{phase:?}: {phases:?} against work {work:?}; {load}"
        );
    }
}

#[test]
fn a_slow_render_shows_in_request_layout() {
    assert_slow_phase_shows("a_slow_render_shows_in_request_layout", SlowPhase::Render);
}

#[test]
fn a_slow_prepaint_shows_in_prepaint() {
    assert_slow_phase_shows("a_slow_prepaint_shows_in_prepaint", SlowPhase::Prepaint);
}

#[test]
fn a_slow_paint_shows_in_paint() {
    assert_slow_phase_shows("a_slow_paint_shows_in_paint", SlowPhase::Paint);
}

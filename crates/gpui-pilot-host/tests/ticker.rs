//! The headless frame clock: absolute deadlines at the launch rate, observed on an idle window.

mod common;

use std::time::{Duration, Instant};

use common::{first_frame, with_demo_at};
use futures::StreamExt as _;

/// The first `n` distinct ticker wakes of the idle demo window, as `(deadline, woke)`.
fn wakes(refresh_hz: u32, n: usize) -> Vec<(Instant, Instant)> {
    with_demo_at(640., 400., 1.0, refresh_hz, move |h| async move {
        first_frame(&h).await;
        let window = h.pilot_window();
        let mut ticks = window.ticks();
        let mut wakes: Vec<(Instant, Instant)> = Vec::new();
        while wakes.len() < n {
            ticks.next().await.expect("the window stays open");
            if let Some(wake) = window.last_wake()
                && wakes.last() != Some(&wake)
            {
                wakes.push(wake);
            }
        }
        wakes
    })
}

#[test]
fn the_ticker_wakes_on_its_deadlines_at_every_rate() {
    if common::load::timing_skipped("the_ticker_wakes_on_its_deadlines_at_every_rate") {
        return;
    }
    for hz in [60, 144, 240] {
        let wakes = wakes(hz, 120);
        let period = Duration::from_nanos(1_000_000_000 / u64::from(hz));
        let mut errors: Vec<Duration> = wakes
            .iter()
            .map(|(deadline, woke)| {
                woke.checked_duration_since(*deadline)
                    .unwrap_or_else(|| panic!("{hz} Hz: woke before its deadline"))
            })
            .collect();
        errors.sort();
        let median = errors[errors.len() / 2];
        eprintln!(
            "{hz} Hz: wake error median {median:?} max {:?}",
            errors.last().unwrap()
        );
        assert!(
            median < Duration::from_micros(500),
            "{hz} Hz: median {median:?}"
        );
        // Consecutive deadlines sit on the grid: whole periods apart, within a nanosecond.
        for pair in wakes.windows(2) {
            let gap = (pair[1].0 - pair[0].0).as_nanos() as f64;
            let periods = gap / period.as_nanos() as f64;
            assert!(
                periods >= 0.999 && (periods - periods.round()).abs() < 1e-3,
                "{hz} Hz: gap {gap} ns"
            );
        }
    }
}

// A wheel event queued before the vblank reaches a real client before its frame callback, so a
// tick never overtakes a notch already due while the hold (20 ms) lasts. A test body resuming
// past the hold says nothing, so the count is only checked when it resumed within it.
#[test]
fn a_tick_waits_for_a_notch_already_due() {
    let (held, resumed) = with_demo_at(640., 400., 1.0, 240, |h| async move {
        first_frame(&h).await;
        let window = h.pilot_window();
        let mut ticks = window.ticks();
        let due = Instant::now();
        window.set_notch_due(Some(due));
        while ticks.try_recv().is_ok() {}
        // Two and more 240 Hz deadlines pass while the notch stays unsent.
        h.cx.background_executor()
            .timer(Duration::from_millis(10))
            .await;
        let resumed = due.elapsed();
        let mut held = 0;
        while ticks.try_recv().is_ok() {
            held += 1;
        }
        window.set_notch_due(None);
        ticks
            .next()
            .await
            .expect("ticks resume once the notch is sent");
        (held, resumed)
    });
    if resumed >= Duration::from_millis(20) {
        eprintln!("resumed {resumed:?} after the notch was due, past the hold: not checked");
        return;
    }
    assert_eq!(held, 0, "ticks ran while a notch was due");
}

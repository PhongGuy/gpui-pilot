//! Frame statistics on hand-built stamp sequences.

use std::time::{Duration, Instant};

use gpui_pilot_protocol::stats::MAX_STAMPS;
use gpui_pilot_protocol::{
    BuildInfo, CountSpread, FrameCost, FrameGpu, FramePhases, FrameReport, GpuCost, GpuWarning,
    Phases, Recorder, Spread,
};
use serde_json::json;

fn us(t0: Instant, micros: u64) -> Instant {
    t0 + Duration::from_micros(micros)
}

fn ms(t0: Instant, millis: f64) -> Instant {
    us(t0, (millis * 1000.0) as u64)
}

fn spread(value: &Option<Spread>) -> (u32, f64, f64, f64, f64) {
    let s = value.as_ref().expect("a spread");
    (s.count, s.median_ms, s.p95_ms, s.p99_ms, s.max_ms)
}

/// Pure animation at 60 Hz: one interval over budget, one idle gap.
fn animation(idle_ms: u64) -> FrameReport {
    let t0 = Instant::now();
    let mut recorder = Recorder::new(t0, 60_000, idle_ms);
    for micros in [0, 16_667, 33_333, 70_000, 300_000] {
        recorder.frame(us(t0, micros), None);
    }
    recorder.finish(ms(t0, 400.0), None)
}

#[test]
fn an_animation_counts_every_non_idle_interval() {
    let report = animation(100);
    assert_eq!((report.refresh_mhz, report.budget_ms), (60_000, 16.667));
    assert_eq!(report.over_budget_threshold_ms, 25.0);
    assert_eq!(
        (report.duration_ms, report.frames, report.idle_ms),
        (400.0, 5, 100)
    );
    assert_eq!(
        spread(&report.intervals),
        (3, 16.667, 36.667, 36.667, 36.667)
    );
    assert_eq!(report.idle_gaps, 1);
    assert_eq!((report.counted_intervals, report.over_budget), (3, 1));
    assert_eq!((report.latency.clone(), report.late), (None, 0));
    assert_eq!(report.send_lag_max_ms, None);
    assert_eq!((report.work.clone(), report.build.clone()), (None, None));
    assert!(!report.truncated);
    assert!(report.warnings.is_empty());
}

#[test]
fn idle_ms_zero_treats_no_interval_as_idle() {
    let report = animation(0);
    assert_eq!(report.idle_gaps, 0);
    assert_eq!(spread(&report.intervals), (4, 16.667, 230.0, 230.0, 230.0));
    assert_eq!((report.counted_intervals, report.over_budget), (4, 2));
}

#[test]
fn with_notches_only_intervals_with_input_in_time_count() {
    let t0 = Instant::now();
    let mut recorder = Recorder::new(t0, 144_000, 100);
    for millis in [0.0, 7.0, 14.0, 30.0, 42.0] {
        recorder.frame(ms(t0, millis), None);
    }
    for (scheduled, sent) in [(1.0, 1.0), (16.0, 18.0), (31.0, 31.5), (50.0, 50.0)] {
        recorder.notch(ms(t0, scheduled), ms(t0, sent));
    }
    let report = recorder.finish(ms(t0, 60.0), None);
    assert_eq!(
        (report.budget_ms, report.over_budget_threshold_ms),
        (6.944, 10.417)
    );
    assert_eq!(spread(&report.intervals), (4, 7.0, 16.0, 16.0, 16.0));
    // 0->7 (notch at 1) and 30->42 (notch at 31.5) are counted; 14->30 is long but its notch
    // came 4 ms after the frame, past half a budget.
    assert_eq!((report.counted_intervals, report.over_budget), (2, 1));
    // Latencies 6, 14 and 11 ms; the notch at 50 ms drew no frame and has none.
    assert_eq!(spread(&report.latency), (3, 11.0, 14.0, 14.0, 14.0));
    assert_eq!(report.late, 1);
    assert_eq!(report.send_lag_max_ms, Some(2.0));
}

#[test]
fn work_and_build_raise_their_warnings() {
    let t0 = Instant::now();
    let mut recorder = Recorder::new(t0, 144_000, 100);
    for (millis, work) in [(0.0, 5), (7.0, 8), (14.0, 9)] {
        recorder.frame(ms(t0, millis), cost(work, Some(1)));
    }
    let report = recorder.finish(ms(t0, 20.0), Some(BuildInfo::new("0", true)));
    assert_eq!(spread(&report.work), (3, 8.0, 9.0, 9.0, 9.0));
    assert_eq!(report.warnings, ["unoptimised_host", "work_exceeds_budget"]);
    for level in ["3", "2", "s"] {
        let report = recorder.finish(ms(t0, 20.0), Some(BuildInfo::new(level, true)));
        assert_eq!(report.warnings, ["work_exceeds_budget"], "{level}");
    }
    let mut quick = Recorder::new(t0, 144_000, 100);
    quick.frame(t0, cost(1, Some(1)));
    let report = quick.finish(ms(t0, 5.0), Some(BuildInfo::new("3", true)));
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

#[test]
fn fewer_than_two_frames_is_not_an_error() {
    let t0 = Instant::now();
    let mut recorder = Recorder::new(t0, 144_000, 100);
    let empty = recorder.finish(ms(t0, 250.0), None);
    assert_eq!((empty.frames, empty.duration_ms), (0, 250.0));
    assert_eq!(
        (empty.intervals.clone(), empty.latency.clone()),
        (None, None)
    );
    assert_eq!(
        (empty.counted_intervals, empty.over_budget, empty.idle_gaps),
        (0, 0, 0)
    );
    recorder.frame(ms(t0, 3.0), None);
    let one = recorder.finish(ms(t0, 250.0), None);
    assert_eq!((one.frames, one.intervals), (1, None));
}

#[test]
fn a_full_buffer_or_an_end_truncates() {
    let t0 = Instant::now();
    let mut frames = Recorder::new(t0, 60_000, 100);
    for i in 0..MAX_STAMPS as u64 + 3 {
        frames.frame(us(t0, i), None);
    }
    let report = frames.finish(ms(t0, 200.0), None);
    assert_eq!(report.frames as usize, MAX_STAMPS);
    assert!(report.truncated);
    assert_eq!(report.warnings, ["truncated"]);

    let mut notches = Recorder::new(t0, 60_000, 100);
    for i in 0..MAX_STAMPS as u64 + 1 {
        notches.notch(us(t0, i), us(t0, i));
    }
    assert!(notches.finish(ms(t0, 200.0), None).truncated);

    let mut ended = Recorder::new(t0, 60_000, 100);
    ended.frame(t0, None);
    ended.end();
    ended.frame(ms(t0, 16.0), None);
    let report = ended.finish(ms(t0, 20.0), None);
    assert_eq!((report.frames, report.truncated), (1, true));
}

#[test]
fn the_report_keeps_nulls_and_omits_absent_work_and_build() {
    let empty = Recorder::new(Instant::now(), 144_000, 100);
    let report = empty.finish(Instant::now(), None);
    let value = serde_json::to_value(&report).unwrap();
    let object = value.as_object().unwrap();
    for key in ["intervals", "latency", "send_lag_max_ms"] {
        assert!(
            object.contains_key(key) && value[key].is_null(),
            "{key}: {value}"
        );
    }
    assert!(
        !object.contains_key("work") && !object.contains_key("build"),
        "{value}"
    );
    assert!(!object.contains_key("render"), "{value}");
    assert!(!object.contains_key("phases"), "{value}");
    assert!(!object.contains_key("gpu"), "{value}");
    assert_eq!(value["warnings"], json!([]));
    assert_eq!(
        serde_json::from_value::<FrameReport>(value).unwrap(),
        report
    );

    let animated = animation(100);
    let value = serde_json::to_value(&animated).unwrap();
    assert_eq!(
        value["intervals"],
        json!({"count": 3, "median_ms": 16.667, "p95_ms": 36.667, "p99_ms": 36.667, "max_ms": 36.667})
    );
}

fn cost(work_ms: u64, render_ms: Option<u64>) -> Option<FrameCost> {
    Some(FrameCost::new(
        Duration::from_millis(work_ms),
        render_ms.map(Duration::from_millis),
    ))
}

#[test]
fn render_spreads_the_frames_that_did_not_read_back() {
    let t0 = Instant::now();
    let mut recorder = Recorder::new(t0, 60_000, 100);
    for (millis, work, render) in [(0.0, 5, Some(1)), (16.0, 6, Some(3)), (33.0, 7, Some(2))] {
        recorder.frame(ms(t0, millis), cost(work, render));
    }
    let report = recorder.finish(ms(t0, 40.0), None);
    assert_eq!(spread(&report.work), (3, 6.0, 7.0, 7.0, 7.0));
    assert_eq!(spread(&report.render), (3, 2.0, 3.0, 3.0, 3.0));
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);

    // A frame that read back has work but no render, and the report says so.
    recorder.frame(ms(t0, 50.0), cost(9, None));
    let report = recorder.finish(ms(t0, 60.0), None);
    assert_eq!((report.frames, spread(&report.render).0), (4, 3));
    assert_eq!(report.warnings, ["readback_in_work"]);
}

#[test]
fn render_is_absent_when_no_frame_measured_it() {
    let t0 = Instant::now();
    let mut read_back = Recorder::new(t0, 60_000, 100);
    read_back.frame(t0, cost(4, None));
    let report = read_back.finish(ms(t0, 20.0), None);
    assert_eq!((report.work.is_some(), report.render.clone()), (true, None));
    assert_eq!(report.warnings, ["readback_in_work"]);

    // A session frame carries no cost at all: neither a render nor a readback warning.
    let mut session = Recorder::new(t0, 60_000, 100);
    session.frame(t0, None);
    let report = session.finish(ms(t0, 20.0), None);
    assert_eq!(report.render, None);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

#[test]
fn a_report_without_render_deserializes_and_none_writes_no_key() {
    let mut recorder = Recorder::new(Instant::now(), 60_000, 100);
    recorder.frame(Instant::now(), cost(2, Some(1)));
    let report = recorder.finish(Instant::now(), None);
    let mut value = serde_json::to_value(&report).unwrap();
    assert_eq!(
        value["render"],
        json!({"count": 1, "median_ms": 1.0, "p95_ms": 1.0, "p99_ms": 1.0, "max_ms": 1.0})
    );
    value.as_object_mut().unwrap().remove("render");
    let old = serde_json::from_value::<FrameReport>(value).unwrap();
    assert_eq!(old.render, None);
    let written = serde_json::to_value(&old).unwrap();
    assert!(written.get("render").is_none(), "{written}");
}

fn of(s: &Spread) -> (u32, f64, f64, f64, f64) {
    (s.count, s.median_ms, s.p95_ms, s.p99_ms, s.max_ms)
}

fn phases_ms(request_layout: u64, prepaint: u64, paint: u64) -> Phases {
    Phases::new(
        Duration::from_millis(request_layout),
        Duration::from_millis(prepaint),
        Duration::from_millis(paint),
    )
}

fn phased(work_ms: u64, request_layout: u64, prepaint: u64, paint: u64) -> Option<FrameCost> {
    cost(work_ms, Some(1)).map(|c| c.with_phases(Some(phases_ms(request_layout, prepaint, paint))))
}

#[test]
fn phases_spread_over_the_frames_that_carry_them() {
    let t0 = Instant::now();
    let mut recorder = Recorder::new(t0, 60_000, 100);
    recorder.frame(ms(t0, 0.0), phased(10, 2, 3, 4));
    recorder.frame(ms(t0, 16.0), phased(12, 4, 1, 6));
    // A present that re-showed an already drawn scene has work but no phases.
    recorder.frame(ms(t0, 33.0), cost(3, Some(1)));
    recorder.frame(ms(t0, 50.0), phased(11, 3, 2, 5));
    let report = recorder.finish(ms(t0, 60.0), None);
    assert_eq!((report.frames, spread(&report.work).0), (4, 4));
    let FramePhases {
        request_layout,
        prepaint,
        paint,
        ..
    } = report.phases.clone().expect("phases");
    assert_eq!(of(&request_layout), (3, 3.0, 4.0, 4.0, 4.0));
    assert_eq!(of(&prepaint), (3, 2.0, 3.0, 3.0, 3.0));
    assert_eq!(of(&paint), (3, 5.0, 6.0, 6.0, 6.0));
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

#[test]
fn phases_are_absent_when_no_frame_carried_them() {
    let t0 = Instant::now();
    let mut headless = Recorder::new(t0, 60_000, 100);
    headless.frame(t0, cost(4, Some(1)));
    assert_eq!(headless.finish(ms(t0, 20.0), None).phases, None);

    let mut session = Recorder::new(t0, 60_000, 100);
    session.frame(t0, None);
    assert_eq!(session.finish(ms(t0, 20.0), None).phases, None);
}

#[test]
fn a_report_without_phases_deserializes_and_none_writes_no_key() {
    let mut recorder = Recorder::new(Instant::now(), 60_000, 100);
    recorder.frame(Instant::now(), phased(9, 1, 2, 3));
    let report = recorder.finish(Instant::now(), None);
    let mut value = serde_json::to_value(&report).unwrap();
    let one =
        |ms: f64| json!({"count": 1, "median_ms": ms, "p95_ms": ms, "p99_ms": ms, "max_ms": ms});
    assert_eq!(
        value["phases"],
        json!({"request_layout": one(1.0), "prepaint": one(2.0), "paint": one(3.0)})
    );
    assert_eq!(
        serde_json::from_value::<FrameReport>(value.clone()).unwrap(),
        report
    );
    value.as_object_mut().unwrap().remove("phases");
    let old = serde_json::from_value::<FrameReport>(value).unwrap();
    assert_eq!(old.phases, None);
    let written = serde_json::to_value(&old).unwrap();
    assert!(written.get("phases").is_none(), "{written}");
}

#[test]
fn frame_costs_hands_back_each_stamps_cost_in_order() {
    let t0 = Instant::now();
    let mut recorder = Recorder::new(t0, 60_000, 100);
    recorder.frame(t0, phased(10, 2, 3, 4));
    recorder.frame(ms(t0, 16.0), None);
    let costs = recorder.frame_costs();
    assert_eq!(costs.len(), 2);
    assert_eq!(costs[0].and_then(|c| c.phases), Some(phases_ms(2, 3, 4)));
    assert_eq!(costs[0].map(|c| c.work), Some(Duration::from_millis(10)));
    assert_eq!(costs[1], None);
}

fn gpu(fragments: u64, time_us: Option<u64>) -> GpuCost {
    GpuCost::new(time_us.map(Duration::from_micros), fragments)
}

fn counts(s: &CountSpread) -> (u32, u64, u64, u64, u64) {
    (s.count, s.median, s.p95, s.p99, s.max)
}

#[test]
fn gpu_spreads_over_the_frames_that_carry_it() {
    let t0 = Instant::now();
    let mut recorder = Recorder::new(t0, 60_000, 100);
    for (i, at) in [0.0, 16.0, 33.0, 50.0].into_iter().enumerate() {
        assert_eq!(recorder.stamped(), i);
        recorder.frame(ms(t0, at), cost(5, Some(1)));
    }
    assert_eq!(recorder.stamped(), 4);
    recorder.set_gpu(0, gpu(300, Some(40)));
    recorder.set_gpu(1, gpu(100, Some(20)));
    // Frame 2 read back, so it has no entry; frame 3's adapter gave no timestamp.
    recorder.set_gpu(3, gpu(200, None));
    let report = recorder.finish(ms(t0, 60.0), None);
    let FrameGpu {
        time, fragments, ..
    } = report.gpu.clone().expect("gpu");
    assert_eq!(counts(&fragments), (3, 200, 300, 300, 300));
    assert_eq!(spread(&time), (2, 0.02, 0.04, 0.04, 0.04));
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

#[test]
fn stamped_stops_growing_once_the_recorder_is_full() {
    let t0 = Instant::now();
    let mut recorder = Recorder::new(t0, 60_000, 100);
    for _ in 0..MAX_STAMPS {
        recorder.frame(t0, None);
    }
    assert_eq!(recorder.stamped(), MAX_STAMPS);
    recorder.frame(t0, cost(1, Some(1)));
    assert_eq!(recorder.stamped(), MAX_STAMPS);
}

#[test]
fn set_gpu_ignores_a_missing_or_uncosted_stamp() {
    let t0 = Instant::now();
    let mut recorder = Recorder::new(t0, 60_000, 100);
    recorder.frame(t0, None);
    recorder.set_gpu(0, gpu(10, None));
    recorder.set_gpu(7, gpu(10, None));
    assert_eq!(recorder.finish(ms(t0, 20.0), None).gpu, None);
}

#[test]
fn the_first_gpu_warning_is_reported_once_after_the_others() {
    let t0 = Instant::now();
    let mut recorder = Recorder::new(t0, 60_000, 100);
    recorder.frame(t0, cost(4, None));
    recorder.warn_gpu(GpuWarning::Misaligned);
    recorder.warn_gpu(GpuWarning::Failed);
    recorder.warn_gpu(GpuWarning::Misaligned);
    let report = recorder.finish(ms(t0, 20.0), None);
    assert_eq!(
        report.warnings,
        ["readback_in_work", "gpu_stats_misaligned"]
    );
    assert_eq!(report.gpu, None);
}

#[test]
fn each_gpu_warning_has_its_token() {
    assert_eq!(GpuWarning::Unsupported.token(), "gpu_stats_unsupported");
    assert_eq!(GpuWarning::Misaligned.token(), "gpu_stats_misaligned");
    assert_eq!(GpuWarning::Failed.token(), "gpu_stats_failed");
    assert_eq!(GpuWarning::Off.token(), "gpu_stats_off");
}

#[test]
fn gpu_omits_an_absent_time_and_an_old_report_deserializes() {
    let t0 = Instant::now();
    let mut recorder = Recorder::new(t0, 60_000, 100);
    recorder.frame(t0, cost(4, Some(1)));
    recorder.set_gpu(0, gpu(2560, None));
    let report = recorder.finish(ms(t0, 20.0), None);
    let mut value = serde_json::to_value(&report).unwrap();
    assert_eq!(
        value["gpu"],
        json!({"fragments": {"count": 1, "median": 2560, "p95": 2560, "p99": 2560, "max": 2560}})
    );
    assert_eq!(
        serde_json::from_value::<FrameReport>(value.clone()).unwrap(),
        report
    );
    value.as_object_mut().unwrap().remove("gpu");
    let old = serde_json::from_value::<FrameReport>(value).unwrap();
    assert_eq!(old.gpu, None);
    let written = serde_json::to_value(&old).unwrap();
    assert!(written.get("gpu").is_none(), "{written}");
}

//! The load line timing assertions append to their failure messages.

#[path = "../../../test-support/load.rs"]
mod load;

#[test]
fn a_load_above_the_cpu_count_is_called_overloaded() {
    let line = load::describe("25.10 20.00 12.50 3/900 1234\n", 16);
    assert_eq!(
        line,
        "load 25.10 20.00 12.50 on 16 cpus, overloaded: a miss here is probably load, rerun serially"
    );
}

#[test]
fn a_quiet_machine_points_at_a_regression() {
    let line = load::describe("0.40 0.50 0.60 1/300 99\n", 16);
    assert!(line.contains("not overloaded"), "{line}");
    assert!(line.contains("load 0.40 0.50 0.60 on 16 cpus"), "{line}");
}

#[test]
fn unreadable_load_is_named_not_guessed() {
    assert_eq!(load::describe("", 8), "load unreadable (8 cpus)");
    assert!(load::report().contains("cpus"));
}

#[test]
fn only_a_skip_timing_value_of_one_skips() {
    assert!(load::skips_timing(Some("1")));
    for value in [None, Some(""), Some("0"), Some("true"), Some(" 1")] {
        assert!(!load::skips_timing(value), "{value:?}");
    }
}

#[test]
fn only_exactly_one_relaxes_the_gpu_stats_tests() {
    assert!(load::skips_gpu_stats(Some("1")));
    for value in [None, Some("0"), Some("true"), Some(""), Some(" 1")] {
        assert!(!load::skips_gpu_stats(value), "{value:?}");
    }
}

const STAT: &str = "cpu  100 20 30 800 50 0 0 0 7 0\ncpu0 50 10 15 400 25 0 0 0 0 0\nintr 1\n";

#[test]
fn cpu_time_counts_idle_and_iowait_as_not_busy() {
    let time = load::parse_cpu_time(STAT).unwrap();
    assert_eq!((time.busy, time.total), (150, 1000));
    assert_eq!(load::parse_cpu_time("intr 1\n"), None);
    assert_eq!(load::parse_cpu_time("cpu  1 2 x 4\n"), None);
    assert!(load::cpu_time().is_some());
}

#[test]
fn busy_share_is_the_busy_part_of_the_time_between_samples() {
    let before = load::parse_cpu_time(STAT).unwrap();
    let after = load::parse_cpu_time("cpu  180 20 30 820 50 0 0 0 0 0\n").unwrap();
    assert_eq!(load::busy_share(before, after), Some(0.8));
    assert_eq!(load::busy_share(before, before), None);
}

#[test]
fn busy_cpus_while_measuring_call_a_low_load_overloaded() {
    let line = load::describe_measured("11.46 9.24 8.69 3/900 1234\n", 16, Some(0.93));
    assert_eq!(
        line,
        "load 11.46 9.24 8.69 on 16 cpus, cpu 93% busy while measuring, overloaded: a miss here \
         is probably load, rerun serially"
    );
}

#[test]
fn a_measurement_on_quiet_cpus_still_points_at_a_regression() {
    let line = load::describe_measured("6.49 7.00 7.10 1/300 99\n", 16, Some(0.47));
    assert!(
        line.contains("cpu 47% busy while measuring, not overloaded"),
        "{line}"
    );
}

#[test]
fn describe_is_describe_measured_without_a_share() {
    assert_eq!(
        load::describe_measured("6.49 7.00 7.10 1/300 99\n", 16, None),
        load::describe("6.49 7.00 7.10 1/300 99\n", 16)
    );
    assert!(load::report_since(load::cpu_time()).contains("cpus"));
}

use load::Round;

#[test]
fn a_round_within_its_budget_passes_however_busy() {
    for busy in [None, Some(0.2), Some(0.95)] {
        assert_eq!(
            load::after_round(70., 70., busy, 1, 3),
            Round::Pass,
            "{busy:?}"
        );
    }
    assert_eq!(load::after_round(12., 70., Some(0.95), 3, 3), Round::Pass);
}

#[test]
fn a_miss_on_a_quiet_machine_fails_in_the_first_round() {
    assert_eq!(load::after_round(70.1, 70., Some(0.4), 1, 3), Round::Fail);
    assert_eq!(
        load::after_round(90., 70., Some(load::CONTENDED_BUSY), 1, 3),
        Round::Fail
    );
}

#[test]
fn a_miss_with_an_unreadable_busy_share_fails() {
    assert_eq!(load::after_round(90., 70., None, 1, 3), Round::Fail);
}

#[test]
fn a_miss_on_an_overloaded_machine_measures_again() {
    assert_eq!(load::after_round(72.7, 70., Some(0.92), 1, 3), Round::Retry);
    assert_eq!(load::after_round(72.7, 70., Some(0.71), 2, 3), Round::Retry);
}

#[test]
fn a_miss_in_the_last_round_fails_however_busy() {
    assert_eq!(load::after_round(72.7, 70., Some(0.92), 3, 3), Round::Fail);
}

#[test]
fn waiting_stops_at_the_first_quiet_window() {
    let mut readings = [Some(0.9), None, Some(0.75), Some(0.3), Some(0.1)].into_iter();
    let mut taken = 0;
    let waited = load::wait_quieter_by(20, || {
        taken += 1;
        readings.next().flatten()
    });
    assert_eq!(taken, 4);
    assert_eq!(
        waited,
        load::Waited {
            windows: 4,
            quiet: Some(0.3)
        }
    );
}

#[test]
fn waiting_stops_at_the_limit_on_a_machine_that_stays_busy() {
    let mut taken = 0;
    let waited = load::wait_quieter_by(20, || {
        taken += 1;
        Some(0.95)
    });
    assert_eq!(taken, 20);
    assert_eq!(
        waited,
        load::Waited {
            windows: 20,
            quiet: None
        }
    );
}

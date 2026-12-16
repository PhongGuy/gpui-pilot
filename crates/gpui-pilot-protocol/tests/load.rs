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

//! Machine load for timing assertions. A budget test that misses prints this beside its numbers,
//! so a miss on a busy machine reads differently from a regression. Included by `#[path]` from
//! each test crate's `common` module, since integration tests cannot share a library.
#![allow(dead_code)] // each including test binary uses a different subset

/// Above this busy share of all CPUs during a measurement (the test's own processes included),
/// a latency budget misses from contention that the lagging one-minute load hides; see
/// docs/research/2026-12-16-session-timing-contention.md.
pub const CONTENDED_BUSY: f64 = 0.7;

/// Machine-wide CPU time from `/proc/stat`'s aggregate line, in clock ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuTime {
    pub busy: u64,
    pub total: u64,
}

/// Parses `/proc/stat` text; `None` without a well-formed aggregate `cpu` line. Idle and
/// iowait (the fourth and fifth fields) count as not busy; guest time, already in user and
/// nice, is not counted again.
pub fn parse_cpu_time(stat: &str) -> Option<CpuTime> {
    let line = stat.lines().find(|line| line.starts_with("cpu "))?;
    let ticks: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    let total: u64 = ticks.iter().take(8).sum();
    let idle = ticks.get(3)? + ticks.get(4)?;
    Some(CpuTime {
        busy: total - idle,
        total,
    })
}

/// The machine's CPU time now, or `None` when `/proc/stat` is unreadable.
pub fn cpu_time() -> Option<CpuTime> {
    parse_cpu_time(&std::fs::read_to_string("/proc/stat").ok()?)
}

/// The busy part of the CPU time that passed between two samples; `None` when none passed.
pub fn busy_share(before: CpuTime, after: CpuTime) -> Option<f64> {
    let total = after.total.checked_sub(before.total).filter(|t| *t > 0)?;
    Some(after.busy.saturating_sub(before.busy) as f64 / total as f64)
}

/// Renders `/proc/loadavg` text and a CPU count as one line, flagging a one-minute load above
/// the CPU count, where a timing miss is more likely load than a regression.
pub fn describe(loadavg: &str, cpus: usize) -> String {
    describe_measured(loadavg, cpus, None)
}

/// As `describe`, adding the busy share of the CPUs while the test measured, which also flags
/// contention above `CONTENDED_BUSY`.
pub fn describe_measured(loadavg: &str, cpus: usize, busy: Option<f64>) -> String {
    let mut fields = loadavg.split_whitespace();
    let (one, five, fifteen) = (fields.next(), fields.next(), fields.next());
    let (Some(one), Some(five), Some(fifteen)) = (one, five, fifteen) else {
        return format!("load unreadable ({cpus} cpus)");
    };
    let loaded = one.parse::<f64>().is_ok_and(|load| load > cpus as f64);
    let contended = busy.is_some_and(|share| share > CONTENDED_BUSY);
    let verdict = if loaded || contended {
        "overloaded: a miss here is probably load, rerun serially"
    } else {
        "not overloaded: a miss here is probably a regression"
    };
    let measured = busy.map_or(String::new(), |share| {
        format!("cpu {:.0}% busy while measuring, ", share * 100.)
    });
    format!("load {one} {five} {fifteen} on {cpus} cpus, {measured}{verdict}")
}

/// The current machine load, for appending to a timing assertion's message.
pub fn report() -> String {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let text = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    describe(&text, cpus)
}

/// As `report`, with the CPUs' busy share since `start`, a `cpu_time` taken as measuring began.
pub fn report_since(start: Option<CpuTime>) -> String {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let text = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let busy = start
        .zip(cpu_time())
        .and_then(|(start, now)| busy_share(start, now));
    describe_measured(&text, cpus, busy)
}

/// Whether a `GPUI_PILOT_SKIP_TIMING` value asks timing tests to skip: exactly `1`.
pub fn skips_timing(value: Option<&str>) -> bool {
    value == Some("1")
}

/// True, after saying so on stderr, when `GPUI_PILOT_SKIP_TIMING=1`. CI sets it: a shared
/// runner misses frame and time budgets for reasons unrelated to the code.
pub fn timing_skipped(test: &str) -> bool {
    let value = std::env::var("GPUI_PILOT_SKIP_TIMING").ok();
    let skip = skips_timing(value.as_deref());
    if skip {
        eprintln!("{test}: timing skipped (GPUI_PILOT_SKIP_TIMING=1)");
    }
    skip
}

/// Whether a `GPUI_PILOT_GPU_STATS_OPTIONAL` value relaxes the GPU stats tests: exactly `1`.
pub fn skips_gpu_stats(value: Option<&str>) -> bool {
    value == Some("1")
}

/// True, after saying so on stderr, when `GPUI_PILOT_GPU_STATS_OPTIONAL=1`: CI's Mesa is
/// untested, so its tests accept missing stats and check present counts only loosely.
pub fn gpu_stats_optional(test: &str) -> bool {
    let value = std::env::var("GPUI_PILOT_GPU_STATS_OPTIONAL").ok();
    let optional = skips_gpu_stats(value.as_deref());
    if optional {
        eprintln!("{test}: GPU stats optional (GPUI_PILOT_GPU_STATS_OPTIONAL=1)");
    }
    optional
}

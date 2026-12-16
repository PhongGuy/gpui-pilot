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
    report_measured(busy_since(start))
}

/// The CPUs' busy share since `start`; `None` when either sample is unreadable.
pub fn busy_since(start: Option<CpuTime>) -> Option<f64> {
    start
        .zip(cpu_time())
        .and_then(|(start, now)| busy_share(start, now))
}

/// As `report`, with a busy share already measured.
pub fn report_measured(busy: Option<f64>) -> String {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let text = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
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

/// What a timing test does after one round of measurements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Round {
    Pass,
    Retry,
    Fail,
}

/// Decides a round (1-based): within budget passes; a miss measures again only while rounds
/// remain and the round's busy share was above `CONTENDED_BUSY`, so load never passes a miss.
/// Accepted hole: an intermittent CPU-heavy regression can pass one round in `max_rounds`.
pub fn after_round(
    slowest_ms: f64,
    budget_ms: f64,
    busy: Option<f64>,
    round: u32,
    max_rounds: u32,
) -> Round {
    if slowest_ms <= budget_ms {
        Round::Pass
    } else if busy.is_some_and(|share| share > CONTENDED_BUSY) && round < max_rounds {
        Round::Retry
    } else {
        Round::Fail
    }
}

/// How a wait for a quieter machine ended: windows sampled, and the quiet share if one came.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Waited {
    pub windows: u32,
    pub quiet: Option<f64>,
}

/// Samples up to `limit` windows with `sample`, stopping at the first that reads below
/// `CONTENDED_BUSY`; an unreadable window counts as busy.
pub fn wait_quieter_by(limit: u32, mut sample: impl FnMut() -> Option<f64>) -> Waited {
    for windows in 1..=limit {
        if let Some(share) = sample().filter(|share| *share < CONTENDED_BUSY) {
            return Waited {
                windows,
                quiet: Some(share),
            };
        }
    }
    Waited {
        windows: limit,
        quiet: None,
    }
}

/// Blocks up to 20 s for a 1 s window with the CPUs under `CONTENDED_BUSY` busy.
pub fn wait_quieter() -> Waited {
    wait_quieter_by(20, || {
        let before = cpu_time();
        std::thread::sleep(std::time::Duration::from_secs(1));
        busy_share(before?, cpu_time()?)
    })
}

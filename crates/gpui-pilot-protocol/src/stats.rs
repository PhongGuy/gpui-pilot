//! Frame-timing statistics: a bounded recorder of frame and notch stamps and the report built
//! from it. Pure std, shared by the headless host and the session agent.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Stamps a recording keeps per kind before it stops collecting and marks itself truncated.
pub const MAX_STAMPS: usize = 100_000;

/// Nearest-rank percentiles of a set of durations, in milliseconds.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Spread {
    pub count: u32,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

/// Nearest-rank percentiles of a set of counts.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CountSpread {
    pub count: u32,
    pub median: u64,
    pub p95: u64,
    pub p99: u64,
    pub max: u64,
}

/// The GPU's cost over the frames that measured it.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameGpu {
    /// GPU time of the main pass; absent when the adapter lacks timestamp queries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<Spread>,
    /// Fragment shader invocations per frame.
    pub fragments: CountSpread,
}

/// Why a recording carries no `gpu`.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuWarning {
    Unsupported,
    Misaligned,
    Failed,
    Off,
}

impl GpuWarning {
    /// The warning's name in a report: `gpu_stats_unsupported`, `gpu_stats_misaligned`,
    /// `gpu_stats_failed` or `gpu_stats_off`.
    pub fn token(self) -> &'static str {
        match self {
            Self::Unsupported => "gpu_stats_unsupported",
            Self::Misaligned => "gpu_stats_misaligned",
            Self::Failed => "gpu_stats_failed",
            Self::Off => "gpu_stats_off",
        }
    }
}

/// One lazily rendered frame's GPU cost.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuCost {
    pub time: Option<Duration>,
    pub fragments: u64,
}

impl GpuCost {
    /// A frame's GPU time (when the adapter measured it) and fragment count.
    pub fn new(time: Option<Duration>, fragments: u64) -> Self {
        Self { time, fragments }
    }
}

/// How the recorded host was compiled.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BuildInfo {
    pub opt_level: String,
    pub debug_assertions: bool,
}

impl BuildInfo {
    /// Describes a build by its `opt-level` and whether debug assertions are on.
    pub fn new(opt_level: impl Into<String>, debug_assertions: bool) -> Self {
        Self {
            opt_level: opt_level.into(),
            debug_assertions,
        }
    }
}

/// The statistics of one recording; milliseconds are rounded to 3 decimals.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameReport {
    pub refresh_mhz: u32,
    pub budget_ms: f64,
    pub over_budget_threshold_ms: f64,
    pub duration_ms: f64,
    pub frames: u32,
    pub truncated: bool,
    pub idle_ms: u64,
    pub intervals: Option<Spread>,
    pub idle_gaps: u32,
    pub counted_intervals: u32,
    pub over_budget: u32,
    pub latency: Option<Spread>,
    pub late: u32,
    pub send_lag_max_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<Spread>,
    /// The renderer's encode and submit of each frame that did not read pixels back; the GPU's
    /// own completion is not in it. Absent when no recorded frame measured it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render: Option<Spread>,
    /// GPUI's draw phases over the frames GPUI drew within their tick. Absent when no recorded
    /// frame carried them (a session, an older host, or frames that only re-presented).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phases: Option<FramePhases>,
    /// GPU time and fragments over the lazily rendered frames. Absent when none was measured;
    /// `warnings` says why when a frame rendered lazily.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<FrameGpu>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<BuildInfo>,
    /// True: the host pinned GPUI's accessibility on for every recorded frame. Absent means not
    /// stated (an older host, a session, no flag), never "off".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub a11y: bool,
    pub warnings: Vec<String>,
}

/// The spread of each GPUI draw phase over the frames that measured them.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FramePhases {
    pub request_layout: Spread,
    pub prepaint: Spread,
    pub paint: Spread,
}

/// GPUI's three draw phases for one frame.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Phases {
    pub request_layout: Duration,
    pub prepaint: Duration,
    pub paint: Duration,
}

impl Phases {
    /// One frame's request_layout, prepaint and paint time.
    pub fn new(request_layout: Duration, prepaint: Duration, paint: Duration) -> Self {
        Self {
            request_layout,
            prepaint,
            paint,
        }
    }
}

/// What one headless frame cost: the work since its tick began, and the renderer's submit
/// within it, `None` when the frame read its pixels back and so also waited on the GPU.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameCost {
    pub work: Duration,
    pub render: Option<Duration>,
    /// GPUI's draw phases, when GPUI drew this frame within its tick.
    pub phases: Option<Phases>,
    /// The GPU's cost, attached after the frame was stamped.
    pub gpu: Option<GpuCost>,
}

impl FrameCost {
    /// A frame's work and, when it did not read back, its render submit; no phases.
    pub fn new(work: Duration, render: Option<Duration>) -> Self {
        Self {
            work,
            render,
            phases: None,
            gpu: None,
        }
    }

    /// The same cost carrying `phases`.
    pub fn with_phases(mut self, phases: Option<Phases>) -> Self {
        self.phases = phases;
        self
    }
}

/// One recording: frame stamps (with the work behind each, headless only) and notch stamps.
#[derive(Debug)]
pub struct Recorder {
    started: Instant,
    refresh_mhz: u32,
    idle_ms: u64,
    a11y: bool,
    frames: Vec<(Instant, Option<FrameCost>)>,
    notches: Vec<(Instant, Instant)>,
    ended: bool,
    truncated: bool,
    gpu_warning: Option<GpuWarning>,
}

impl Recorder {
    /// Starts an empty recording at `started` for a display refreshing at `refresh_mhz`.
    pub fn new(started: Instant, refresh_mhz: u32, idle_ms: u64) -> Self {
        Self {
            started,
            refresh_mhz,
            idle_ms,
            a11y: false,
            frames: Vec::new(),
            notches: Vec::new(),
            ended: false,
            truncated: false,
            gpu_warning: None,
        }
    }

    /// Marks the recording as made with accessibility on; `finish` reports it.
    pub fn with_a11y(mut self, a11y: bool) -> Self {
        self.a11y = a11y;
        self
    }

    /// Stamps a drawn frame; once ended or full the stamp is dropped and the recording truncated.
    pub fn frame(&mut self, at: Instant, cost: Option<FrameCost>) {
        if self.accepts(self.frames.len()) {
            self.frames.push((at, cost));
        }
    }

    /// How many frames are stamped; a frame's stamp index is this value just before `frame`.
    pub fn stamped(&self) -> usize {
        self.frames.len()
    }

    /// Attaches `gpu` to stamp `stamp`; a no-op on a missing stamp or one with no cost.
    pub fn set_gpu(&mut self, stamp: usize, gpu: GpuCost) {
        if let Some((_, Some(cost))) = self.frames.get_mut(stamp) {
            cost.gpu = Some(gpu);
        }
    }

    /// Records why GPU stats are missing; the first warning wins.
    pub fn warn_gpu(&mut self, warning: GpuWarning) {
        self.gpu_warning.get_or_insert(warning);
    }

    /// Stamps a wheel notch due at `scheduled` and sent at `sent`; dropped like `frame` when full.
    pub fn notch(&mut self, scheduled: Instant, sent: Instant) {
        if self.accepts(self.notches.len()) {
            self.notches.push((scheduled, sent));
        }
    }

    /// Stops collecting and marks the recording truncated.
    pub fn end(&mut self) {
        self.ended = true;
        self.truncated = true;
    }

    fn accepts(&mut self, len: usize) -> bool {
        if self.ended || len >= MAX_STAMPS {
            self.truncated = true;
            return false;
        }
        true
    }

    /// Each stamped frame's cost, in stamp order; for host tests.
    #[doc(hidden)]
    pub fn frame_costs(&self) -> Vec<Option<FrameCost>> {
        self.frames.iter().map(|(_, cost)| *cost).collect()
    }

    /// Builds the report of everything collected up to `stopped`; the recorder stays usable.
    pub fn finish(&self, stopped: Instant, build: Option<BuildInfo>) -> FrameReport {
        let budget = 1e6 / f64::from(self.refresh_mhz);
        let threshold = 1.5 * budget;
        let half_budget = Duration::from_secs_f64(budget / 2.0 / 1e3);

        // Both stamp lists are swept with binary search, so they are sorted once up front.
        let mut frames: Vec<Instant> = self.frames.iter().map(|(at, _)| *at).collect();
        frames.sort_unstable();
        let mut sents: Vec<Instant> = self.notches.iter().map(|(_, sent)| *sent).collect();
        sents.sort_unstable();

        // An interval is eligible unless it is an idle gap; with notches it counts only when
        // some notch was sent within half a budget after the frame that opened it.
        let mut intervals = Vec::new();
        let (mut idle_gaps, mut counted, mut over) = (0, 0, 0);
        for pair in frames.windows(2) {
            let gap = millis(pair[1] - pair[0]);
            if self.idle_ms > 0 && gap > self.idle_ms as f64 {
                idle_gaps += 1;
                continue;
            }
            intervals.push(gap);
            let next = sents.partition_point(|sent| *sent <= pair[0]);
            if sents.is_empty() || sents.get(next).is_some_and(|s| *s <= pair[0] + half_budget) {
                counted += 1;
                if gap > threshold {
                    over += 1;
                }
            }
        }

        // A notch's latency runs from when it was due to the first frame strictly after it was
        // sent; a notch no frame followed has none.
        let latencies: Vec<f64> = self
            .notches
            .iter()
            .filter_map(|(scheduled, sent)| {
                let drawn = frames.get(frames.partition_point(|at| at <= sent))?;
                Some(millis(drawn.saturating_duration_since(*scheduled)))
            })
            .collect();
        let late = latencies.iter().filter(|l| **l > 2.0 * budget).count() as u32;
        let send_lag_max = self
            .notches
            .iter()
            .map(|(scheduled, sent)| millis(sent.saturating_duration_since(*scheduled)))
            .reduce(f64::max);

        let works: Vec<f64> = self
            .frames
            .iter()
            .filter_map(|(_, cost)| cost.map(|c| millis(c.work)))
            .collect();
        let work_median = percentile(&sorted(&works), 50);
        // Only lazy frames measure a render; a costed frame without one waited on a readback.
        let costs = || self.frames.iter().filter_map(|(_, cost)| *cost);
        let renders: Vec<f64> = costs().filter_map(|c| c.render.map(millis)).collect();
        let read_back = costs().any(|c| c.render.is_none());
        // Phases spread only over the frames that measured them, so a present-only frame does
        // not count as a zero-cost draw.
        let (mut layouts, mut prepaints, mut paints) = (Vec::new(), Vec::new(), Vec::new());
        for p in costs().filter_map(|c| c.phases) {
            layouts.push(millis(p.request_layout));
            prepaints.push(millis(p.prepaint));
            paints.push(millis(p.paint));
        }
        let phases = (|| {
            Some(FramePhases {
                request_layout: spread(&layouts)?,
                prepaint: spread(&prepaints)?,
                paint: spread(&paints)?,
            })
        })();

        // Fragments spread over every frame that has a GPU cost; time only over those whose
        // adapter measured it.
        let gpus: Vec<GpuCost> = costs().filter_map(|c| c.gpu).collect();
        let gpu = (|| {
            let mut fragments: Vec<u64> = gpus.iter().map(|g| g.fragments).collect();
            fragments.sort_unstable();
            let at = |p| percentile(&fragments, p);
            let times: Vec<f64> = gpus.iter().filter_map(|g| g.time.map(millis)).collect();
            Some(FrameGpu {
                time: spread(&times),
                fragments: CountSpread {
                    count: fragments.len() as u32,
                    median: at(50)?,
                    p95: at(95)?,
                    p99: at(99)?,
                    max: *fragments.last()?,
                },
            })
        })();

        let mut warnings = Vec::new();
        let unoptimised = build
            .as_ref()
            .and_then(|b| b.opt_level.parse::<u32>().ok())
            .is_some_and(|level| level < 2);
        if unoptimised {
            warnings.push("unoptimised_host".to_owned());
        }
        if work_median.is_some_and(|median| median > budget) {
            warnings.push("work_exceeds_budget".to_owned());
        }
        if self.truncated {
            warnings.push("truncated".to_owned());
        }
        if read_back {
            warnings.push("readback_in_work".to_owned());
        }
        if let Some(warning) = self.gpu_warning {
            warnings.push(warning.token().to_owned());
        }

        FrameReport {
            refresh_mhz: self.refresh_mhz,
            budget_ms: round(budget),
            over_budget_threshold_ms: round(threshold),
            duration_ms: round(millis(stopped.saturating_duration_since(self.started))),
            frames: self.frames.len() as u32,
            truncated: self.truncated,
            idle_ms: self.idle_ms,
            intervals: spread(&intervals),
            idle_gaps,
            counted_intervals: counted,
            over_budget: over,
            latency: spread(&latencies),
            late,
            send_lag_max_ms: send_lag_max.map(round),
            work: spread(&works),
            render: spread(&renders),
            phases,
            gpu,
            build,
            a11y: self.a11y,
            warnings,
        }
    }
}

fn millis(d: Duration) -> f64 {
    d.as_nanos() as f64 / 1e6
}

fn round(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}

fn sorted(values: &[f64]) -> Vec<f64> {
    let mut values = values.to_vec();
    values.sort_unstable_by(f64::total_cmp);
    values
}

/// Nearest-rank percentile of already sorted values: `sorted[ceil(p * n / 100) - 1]`.
fn percentile<T: Copy>(sorted: &[T], p: usize) -> Option<T> {
    let rank = (p * sorted.len()).div_ceil(100).max(1);
    sorted.get(rank - 1).copied()
}

fn spread(values: &[f64]) -> Option<Spread> {
    let values = sorted(values);
    let at = |p| percentile(&values, p).map(round);
    Some(Spread {
        count: values.len() as u32,
        median_ms: at(50)?,
        p95_ms: at(95)?,
        p99_ms: at(99)?,
        max_ms: round(*values.last()?),
    })
}

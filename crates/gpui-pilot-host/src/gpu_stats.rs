//! Which GPU stats belong to which recorded frame: a window's ledger of lazy renders, when to
//! drain the renderer's query results, and how drained entries pair with recorder stamps.

// Removed once the window drives the ledger.
#![cfg_attr(not(test), allow(dead_code))]

use anyhow::{Result, anyhow};
use gpui_kit::{GpuStats, GpuStatsUnsupported};
use gpui_pilot_protocol::{GpuCost, GpuWarning};

/// Lazy frames between drains outside a recording, so the renderer's queue stays short.
pub(crate) const DRAIN_EVERY: u32 = 64;
/// A fragment count above the window's device pixels times this is a fault, not a scene.
pub(crate) const SANE_LAYERS: u64 = 4096;

/// What a recording learned about its lazy frames' GPU cost.
#[derive(Debug, PartialEq)]
pub(crate) enum GpuOutcome {
    /// (recorder stamp, cost), in stamp order.
    Costs(Vec<(usize, GpuCost)>),
    Warn(GpuWarning),
    /// No lazy frame was recorded.
    Nothing,
}

#[derive(Clone, Copy, PartialEq)]
enum Health {
    Live,
    /// The adapter answered `GpuStatsUnsupported`: never asked again.
    Unsupported,
    /// A render or drain failed, or a count was implausible: never drained again, since a
    /// query orphaned by a failed render may never resolve.
    Poisoned,
}

#[derive(Default)]
struct Recording {
    stamps: Vec<usize>,
    /// Paired once when the recorder filled; later frames are counted like unrecorded ones.
    truncated: Option<GpuOutcome>,
}

/// One window's bookkeeping between its successful lazy renders and the renderer's GPU stats.
pub(crate) struct GpuLedger {
    measuring: bool,
    health: Health,
    /// Lazy renders since the last drain outside a recording.
    unread: u32,
    /// The largest frame, in device pixels, since the last drain: the sanity bound's base.
    widest: u64,
    recording: Option<Recording>,
}

impl GpuLedger {
    /// `measuring`: built with `gpu-stats` (the window passes `cfg!(feature = "gpu-stats")`).
    pub(crate) fn new(measuring: bool) -> Self {
        Self {
            measuring,
            health: Health::Live,
            unread: 0,
            widest: 0,
            recording: None,
        }
    }

    pub(crate) fn poisoned(&self) -> bool {
        self.health == Health::Poisoned
    }

    /// Starts a recording, dropping whatever earlier frames left in the queue.
    pub(crate) fn start(&mut self, take: impl FnOnce() -> Result<GpuStats>) {
        self.drain(take);
        self.recording = Some(Recording::default());
    }

    /// A lazy render succeeded. `stamp`: the frame's recorder index; `None` outside a
    /// recording, or at truncation. `device_pixels`: the frame's target width times height.
    pub(crate) fn rendered(
        &mut self,
        stamp: Option<usize>,
        device_pixels: u64,
        take: impl FnOnce() -> Result<GpuStats>,
    ) {
        self.widest = self.widest.max(device_pixels);
        // Inside an untruncated recording nothing may wait on the GPU: a stamp is only noted,
        // and the first unstamped frame pairs everything so far in one drain.
        if let Some(recording) = self.recording.as_mut().filter(|r| r.truncated.is_none()) {
            match stamp {
                Some(stamp) => recording.stamps.push(stamp),
                None if self.measuring => {
                    let stats = self.drain(take);
                    let health = self.health;
                    if let Some(recording) = self.recording.as_mut() {
                        let paired = pair(health, stats, &recording.stamps, true);
                        recording.truncated = Some(paired);
                    }
                }
                None => {}
            }
            return;
        }
        self.unread += 1;
        if self.unread >= DRAIN_EVERY {
            self.drain(take);
        }
    }

    /// A render failed: its queries may never resolve, so this window stops measuring.
    pub(crate) fn render_failed(&mut self, error: &str) {
        if self.measuring {
            self.poison(&anyhow!("{error}"));
        }
    }

    /// The window read a frame back; outside a recording that wait is a free moment to drain.
    pub(crate) fn read_back(&mut self, take: impl FnOnce() -> Result<GpuStats>) {
        if self.recording.is_none() {
            self.drain(take);
        }
    }

    /// Ends the recording and reports its lazy frames' costs, or why there are none.
    pub(crate) fn stop(&mut self, take: impl FnOnce() -> Result<GpuStats>) -> GpuOutcome {
        let recording = self.recording.take().unwrap_or_default();
        if !self.measuring {
            return match recording.stamps.is_empty() {
                true => GpuOutcome::Nothing,
                false => GpuOutcome::Warn(GpuWarning::Off),
            };
        }
        if let Some(outcome) = recording.truncated {
            self.drain(take);
            return match self.poisoned() {
                true => GpuOutcome::Warn(GpuWarning::Failed),
                false => outcome,
            };
        }
        if self.poisoned() {
            return GpuOutcome::Warn(GpuWarning::Failed);
        }
        if recording.stamps.is_empty() {
            return GpuOutcome::Nothing;
        }
        let stats = self.drain(take);
        pair(self.health, stats, &recording.stamps, false)
    }

    /// Takes the renderer's queued stats while healthy, checking every count against the
    /// sanity bound; resets the drain counters either way.
    fn drain(&mut self, take: impl FnOnce() -> Result<GpuStats>) -> Option<GpuStats> {
        let bound = self.widest.saturating_mul(SANE_LAYERS);
        (self.unread, self.widest) = (0, 0);
        if !self.measuring || self.health != Health::Live {
            return None;
        }
        match take() {
            Ok(stats) => {
                let implausible = stats
                    .fragment_shader_invocations
                    .iter()
                    .find(|c| **c > bound);
                if let Some(count) = implausible {
                    self.poison(&anyhow!("a fragment count of {count} is above {bound}"));
                    return None;
                }
                Some(stats)
            }
            Err(error) if error.is::<GpuStatsUnsupported>() => {
                self.health = Health::Unsupported;
                None
            }
            Err(error) => {
                self.poison(&error);
                None
            }
        }
    }

    fn poison(&mut self, error: &anyhow::Error) {
        if self.health != Health::Poisoned {
            eprintln!(
                "gpui-pilot-host: a render failed or a GPU count was implausible, this window \
                 stops measuring: {error:#}"
            );
        }
        self.health = Health::Poisoned;
    }
}

/// Pairs drained entries with the stamped frames by position. At truncation, entries past them
/// belong to unstamped frames and are dropped; at `stop` every entry must have its frame.
fn pair(health: Health, stats: Option<GpuStats>, stamps: &[usize], truncating: bool) -> GpuOutcome {
    let Some(stats) = stats else {
        return GpuOutcome::Warn(match health {
            Health::Poisoned => GpuWarning::Failed,
            _ => GpuWarning::Unsupported,
        });
    };
    let (fragments, times) = (stats.fragment_shader_invocations, stats.frame_times);
    if fragments.is_empty() {
        return GpuOutcome::Warn(GpuWarning::Unsupported);
    }
    let fits = |len: usize| match truncating {
        true => len >= stamps.len(),
        false => len == stamps.len(),
    };
    if !fits(fragments.len()) || (!times.is_empty() && !fits(times.len())) {
        return GpuOutcome::Warn(GpuWarning::Misaligned);
    }
    let cost = |i: usize| GpuCost::new(times.get(i).copied(), fragments[i]);
    GpuOutcome::Costs(
        stamps
            .iter()
            .enumerate()
            .map(|(i, s)| (*s, cost(i)))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::anyhow;

    use super::*;

    /// A renderer's stats queue: each lazy render queues an entry until a take hands them back,
    /// plus `extra` entries or minus `missing` ones, to skew the count.
    #[derive(Default)]
    struct FakeGpu {
        queued: Vec<u64>,
        takes: u32,
        unsupported: bool,
        no_statistics: bool,
        fail: bool,
        extra: usize,
        missing: usize,
    }

    impl FakeGpu {
        fn take(&mut self) -> Result<GpuStats> {
            self.takes += 1;
            if self.unsupported {
                return Err(GpuStatsUnsupported.into());
            }
            if self.fail {
                return Err(anyhow!("waiting for GPU frame queries: timed out"));
            }
            let mut fragments = std::mem::take(&mut self.queued);
            fragments.extend(std::iter::repeat_n(1, self.extra));
            fragments.truncate(fragments.len().saturating_sub(self.missing));
            Ok(GpuStats {
                frame_times: fragments
                    .iter()
                    .map(|f| Duration::from_micros(*f))
                    .collect(),
                vertex_shader_invocations: vec![0; fragments.len()],
                fragment_shader_invocations: if self.no_statistics {
                    Vec::new()
                } else {
                    fragments
                },
            })
        }
    }

    fn cost(fragments: u64) -> GpuCost {
        GpuCost::new(Some(Duration::from_micros(fragments)), fragments)
    }

    /// One successful lazy render of `fragments`, reported to the ledger with `stamp`.
    fn lazy(ledger: &mut GpuLedger, gpu: &mut FakeGpu, fragments: u64, stamp: Option<usize>) {
        gpu.queued.push(fragments);
        ledger.rendered(stamp, PIXELS, || gpu.take());
    }

    /// The fake window's device pixels: counts above 4 096 000 are faults.
    const PIXELS: u64 = 1_000;

    fn fresh(gpu: FakeGpu) -> (GpuLedger, FakeGpu) {
        (GpuLedger::new(true), gpu)
    }

    #[test]
    fn lazy_frames_pair_with_their_stamps_and_readbacks_take_no_entry() {
        let (mut ledger, mut gpu) = fresh(FakeGpu::default());
        ledger.start(|| gpu.take());
        lazy(&mut ledger, &mut gpu, 10, Some(0));
        // Stamp 1 was read back: the renderer queued nothing and the ledger heard nothing.
        lazy(&mut ledger, &mut gpu, 30, Some(2));
        let expected = GpuOutcome::Costs(vec![(0, cost(10)), (2, cost(30))]);
        assert_eq!(ledger.stop(|| gpu.take()), expected);
        assert_eq!(gpu.takes, 2);
    }

    #[test]
    fn frames_before_start_are_drained_and_dropped() {
        let (mut ledger, mut gpu) = fresh(FakeGpu::default());
        for fragments in [1, 2, 3] {
            lazy(&mut ledger, &mut gpu, fragments, None);
        }
        ledger.start(|| gpu.take());
        lazy(&mut ledger, &mut gpu, 40, Some(0));
        assert_eq!(
            ledger.stop(|| gpu.take()),
            GpuOutcome::Costs(vec![(0, cost(40))])
        );
        assert_eq!(gpu.takes, 2);
    }

    #[test]
    fn outside_a_recording_it_drains_every_64_frames_and_after_a_readback() {
        let (mut ledger, mut gpu) = fresh(FakeGpu::default());
        for _ in 0..130 {
            lazy(&mut ledger, &mut gpu, 5, None);
        }
        assert_eq!((gpu.takes, gpu.queued.len()), (2, 2));
        ledger.read_back(|| gpu.take());
        assert_eq!((gpu.takes, gpu.queued.len()), (3, 0));
    }

    #[test]
    fn a_recording_drains_only_at_start_and_stop() {
        let (mut ledger, mut gpu) = fresh(FakeGpu::default());
        ledger.start(|| gpu.take());
        for stamp in 0..130 {
            lazy(&mut ledger, &mut gpu, stamp as u64, Some(stamp));
        }
        ledger.read_back(|| gpu.take());
        assert_eq!(gpu.takes, 1, "no drain may wait on the GPU mid-recording");
        let GpuOutcome::Costs(costs) = ledger.stop(|| gpu.take()) else {
            panic!("expected costs");
        };
        assert_eq!((costs.len(), costs[129]), (130, (129, cost(129))));
        assert_eq!(gpu.takes, 2);
    }

    #[test]
    fn truncation_keeps_the_stamped_frames_drops_later_entries_then_drains_every_64() {
        let (mut ledger, mut gpu) = fresh(FakeGpu::default());
        ledger.start(|| gpu.take());
        lazy(&mut ledger, &mut gpu, 10, Some(0));
        lazy(&mut ledger, &mut gpu, 20, Some(1));
        // The recorder is full: this frame got no stamp, and a stray entry follows it.
        gpu.extra = 1;
        lazy(&mut ledger, &mut gpu, 30, None);
        gpu.extra = 0;
        assert_eq!(gpu.takes, 2);
        for _ in 0..70 {
            lazy(&mut ledger, &mut gpu, 5, None);
        }
        assert_eq!(gpu.takes, 3);
        let expected = GpuOutcome::Costs(vec![(0, cost(10)), (1, cost(20))]);
        assert_eq!(ledger.stop(|| gpu.take()), expected);
        assert_eq!(gpu.takes, 4);
    }

    #[test]
    fn truncation_with_fewer_entries_than_stamped_frames_is_misaligned() {
        let (mut ledger, mut gpu) = fresh(FakeGpu::default());
        ledger.start(|| gpu.take());
        lazy(&mut ledger, &mut gpu, 10, Some(0));
        lazy(&mut ledger, &mut gpu, 20, Some(1));
        gpu.missing = 2;
        lazy(&mut ledger, &mut gpu, 30, None);
        gpu.missing = 0;
        assert_eq!(
            ledger.stop(|| gpu.take()),
            GpuOutcome::Warn(GpuWarning::Misaligned)
        );
    }

    #[test]
    fn missing_statistics_warn_unsupported_and_an_unsupported_adapter_is_asked_once() {
        for no_statistics in [false, true] {
            let (mut ledger, mut gpu) = fresh(FakeGpu {
                unsupported: !no_statistics,
                no_statistics,
                ..FakeGpu::default()
            });
            for _ in 0..2 {
                ledger.start(|| gpu.take());
                lazy(&mut ledger, &mut gpu, 10, Some(0));
                let warned = ledger.stop(|| gpu.take());
                assert_eq!(warned, GpuOutcome::Warn(GpuWarning::Unsupported));
            }
            assert_eq!(gpu.takes, if no_statistics { 4 } else { 1 });
            assert!(!ledger.poisoned());
        }
    }

    #[test]
    fn a_recording_without_lazy_frames_reports_nothing() {
        for unsupported in [false, true] {
            let (mut ledger, mut gpu) = fresh(FakeGpu {
                unsupported,
                ..FakeGpu::default()
            });
            ledger.start(|| gpu.take());
            assert_eq!(ledger.stop(|| gpu.take()), GpuOutcome::Nothing);
        }
        let mut ledger = GpuLedger::new(true);
        assert_eq!(
            ledger.stop(|| unreachable!("no recording")),
            GpuOutcome::Nothing
        );
    }

    #[test]
    fn at_stop_any_entry_count_that_differs_is_misaligned() {
        for (extra, missing) in [(1, 0), (0, 1)] {
            let (mut ledger, mut gpu) = fresh(FakeGpu::default());
            ledger.start(|| gpu.take());
            lazy(&mut ledger, &mut gpu, 10, Some(0));
            lazy(&mut ledger, &mut gpu, 20, Some(1));
            (gpu.extra, gpu.missing) = (extra, missing);
            let warned = ledger.stop(|| gpu.take());
            assert_eq!(
                warned,
                GpuOutcome::Warn(GpuWarning::Misaligned),
                "{extra} {missing}"
            );
        }
    }

    #[test]
    fn a_failed_render_poisons_for_good_and_never_drains_again() {
        // Outside a recording.
        let (mut ledger, mut gpu) = fresh(FakeGpu::default());
        lazy(&mut ledger, &mut gpu, 10, None);
        ledger.render_failed("device lost");
        assert!(ledger.poisoned());
        for _ in 0..100 {
            lazy(&mut ledger, &mut gpu, 5, None);
        }
        ledger.read_back(|| gpu.take());
        ledger.start(|| gpu.take());
        assert_eq!(
            ledger.stop(|| gpu.take()),
            GpuOutcome::Warn(GpuWarning::Failed)
        );
        assert_eq!(gpu.takes, 0, "an orphaned query is never resolved");
        // Inside one.
        let (mut ledger, mut gpu) = fresh(FakeGpu::default());
        ledger.start(|| gpu.take());
        lazy(&mut ledger, &mut gpu, 10, Some(0));
        ledger.render_failed("device lost");
        assert_eq!(
            ledger.stop(|| gpu.take()),
            GpuOutcome::Warn(GpuWarning::Failed)
        );
        assert_eq!(gpu.takes, 1);
    }

    #[test]
    fn a_count_past_4096_layers_of_the_window_poisons() {
        // A stale timestamp read back as counts: nanoseconds, about 1.8e18, 50 ms apart.
        let (mut ledger, mut gpu) = fresh(FakeGpu::default());
        ledger.start(|| gpu.take());
        lazy(&mut ledger, &mut gpu, 1_797_251_219_428_684_800, Some(0));
        lazy(&mut ledger, &mut gpu, 1_797_251_219_478_585_344, Some(1));
        assert_eq!(
            ledger.stop(|| gpu.take()),
            GpuOutcome::Warn(GpuWarning::Failed)
        );
        assert!(ledger.poisoned());
        // Exactly 4096 layers is sane; past it, a discarded drain outside a recording poisons too.
        let (mut ledger, mut gpu) = fresh(FakeGpu::default());
        ledger.start(|| gpu.take());
        lazy(&mut ledger, &mut gpu, PIXELS * 4096, Some(0));
        let kept = GpuOutcome::Costs(vec![(0, cost(PIXELS * 4096))]);
        assert_eq!(ledger.stop(|| gpu.take()), kept);
        lazy(&mut ledger, &mut gpu, PIXELS * 4096 + 1, None);
        ledger.read_back(|| gpu.take());
        assert!(ledger.poisoned());
    }

    #[test]
    fn a_host_built_without_gpu_stats_never_drains_and_warns_off() {
        let (mut ledger, mut gpu) = (GpuLedger::new(false), FakeGpu::default());
        for _ in 0..100 {
            lazy(&mut ledger, &mut gpu, 5, None);
        }
        ledger.start(|| gpu.take());
        assert_eq!(ledger.stop(|| gpu.take()), GpuOutcome::Nothing);
        ledger.start(|| gpu.take());
        lazy(&mut ledger, &mut gpu, 5, Some(0));
        assert_eq!(
            ledger.stop(|| gpu.take()),
            GpuOutcome::Warn(GpuWarning::Off)
        );
        assert_eq!(gpu.takes, 0);
        assert!(!ledger.poisoned());
    }

    #[test]
    fn a_failed_drain_poisons_and_later_recordings_report_failed() {
        let (mut ledger, mut gpu) = fresh(FakeGpu::default());
        ledger.start(|| gpu.take());
        lazy(&mut ledger, &mut gpu, 10, Some(0));
        gpu.fail = true;
        assert_eq!(
            ledger.stop(|| gpu.take()),
            GpuOutcome::Warn(GpuWarning::Failed)
        );
        assert!(ledger.poisoned());
        gpu.fail = false;
        ledger.start(|| gpu.take());
        assert_eq!(
            ledger.stop(|| gpu.take()),
            GpuOutcome::Warn(GpuWarning::Failed)
        );
        assert_eq!(gpu.takes, 2);
    }
}

//! GPUI's draw phases for headless frame recordings, read from gpui-pre's profiler.

use std::time::Instant;

use gpui_kit::{DrawPhases, FrameEvent, FrameTiming, FrameTimingCollector, WindowId};
use gpui_pilot_protocol::Phases;

// The profiler API is feature-gated and moves with gpui-pre; bind what the host reads so a
// gpui-kit bump that changes it fails this build instead of a recording.
const _: fn(bool) -> bool = gpui_kit::set_trace_enabled;
const _: fn() -> bool = gpui_kit::trace_enabled;
const _: fn() -> FrameTimingCollector = FrameTimingCollector::new;
const _: fn(&mut FrameTimingCollector) -> Vec<FrameEvent> = FrameTimingCollector::collect_unseen;

/// GPUI's trace for one recording: on at start, off when dropped only if start turned it on,
/// so a window the app removes mid-recording ends its trace too.
pub(crate) struct PhaseTrace {
    collector: FrameTimingCollector,
    enabled_here: bool,
}

impl PhaseTrace {
    /// Turns GPUI's trace on and starts reading its frame ring from now.
    // The collector comes after the switch: turning trace off resets the ring's count, so a
    // collector from before would skip the first draws.
    pub(crate) fn start() -> Self {
        let enabled_here = !gpui_kit::trace_enabled();
        gpui_kit::set_trace_enabled(true);
        Self {
            collector: FrameTimingCollector::new(),
            enabled_here,
        }
    }

    /// Drains GPUI's new frame events and picks `window`'s phases drawn since `since`.
    pub(crate) fn phases_since(&mut self, window: WindowId, since: Instant) -> Option<Phases> {
        drawn_phases(&self.collector.collect_unseen(), window, since)
    }
}

impl Drop for PhaseTrace {
    /// Turns GPUI's trace off, unless the app had it on before the recording.
    fn drop(&mut self) {
        if self.enabled_here {
            gpui_kit::set_trace_enabled(false);
        }
    }
}

/// The phases of the last `Draw` of `window` that started at or after `since`.
// A draw that started before the tick belongs to an earlier frame, and a later draw in the same
// tick replaces what an earlier one painted, so only the last one describes this frame.
pub(crate) fn drawn_phases(
    events: &[FrameEvent],
    window: WindowId,
    since: Instant,
) -> Option<Phases> {
    events.iter().rev().find_map(|event| match event {
        FrameEvent::Draw(FrameTiming {
            window_id,
            draw_start,
            phases:
                DrawPhases {
                    request_layout,
                    prepaint,
                    paint,
                },
            ..
        }) if *window_id == window && *draw_start >= since => {
            Some(Phases::new(*request_layout, *prepaint, *paint))
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn draw(window: u64, start: Instant, ms: [u64; 3]) -> FrameEvent {
        let [request_layout, prepaint, paint] = ms.map(Duration::from_millis);
        FrameEvent::Draw(FrameTiming {
            window_id: WindowId::from(window),
            dirty_at: None,
            invalidations: 1,
            draw_start: start,
            draw_end: start + request_layout + prepaint + paint,
            refresh_interval: None,
            signal_at: None,
            phases: DrawPhases {
                request_layout,
                prepaint,
                paint,
            },
        })
    }

    fn phases(ms: [u64; 3]) -> Phases {
        let [request_layout, prepaint, paint] = ms.map(Duration::from_millis);
        Phases::new(request_layout, prepaint, paint)
    }

    #[test]
    fn the_last_draw_of_this_window_since_the_tick_wins() {
        let tick = Instant::now();
        let events = [
            draw(1, tick, [1, 1, 1]),
            draw(2, tick + Duration::from_millis(1), [9, 9, 9]),
            draw(1, tick + Duration::from_millis(2), [2, 3, 4]),
        ];
        assert_eq!(
            drawn_phases(&events, WindowId::from(1), tick),
            Some(phases([2, 3, 4]))
        );
    }

    #[test]
    fn a_draw_starting_at_the_tick_counts() {
        let tick = Instant::now();
        let events = [draw(1, tick, [1, 2, 3])];
        assert_eq!(
            drawn_phases(&events, WindowId::from(1), tick),
            Some(phases([1, 2, 3]))
        );
    }

    #[test]
    fn a_draw_before_the_tick_or_of_another_window_is_dropped() {
        let tick = Instant::now();
        let early = draw(1, tick - Duration::from_millis(15), [1, 2, 3]);
        assert_eq!(drawn_phases(&[early], WindowId::from(1), tick), None);
        assert_eq!(
            drawn_phases(&[draw(2, tick, [1, 2, 3])], WindowId::from(1), tick),
            None
        );
        assert_eq!(drawn_phases(&[], WindowId::from(1), tick), None);
    }
}

//! GPUI's draw phases for headless frame recordings, read from gpui-pre's profiler.

use std::time::{Duration, Instant};

use gpui_kit::{DrawPhases, FrameEvent, FrameTiming, FrameTimingCollector, WindowId};

// The profiler API is feature-gated and moves with gpui-pre; bind what the host reads so a
// gpui-kit bump that changes it fails this build instead of a recording.
const _: fn(bool) -> bool = gpui_kit::set_trace_enabled;
const _: fn() -> bool = gpui_kit::trace_enabled;
const _: fn() -> FrameTimingCollector = FrameTimingCollector::new;
const _: fn(&mut FrameTimingCollector) -> Vec<FrameEvent> = FrameTimingCollector::collect_unseen;

#[allow(dead_code)]
fn bound_draw_fields(event: FrameEvent) -> Option<(WindowId, Instant, [Duration; 3])> {
    match event {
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
        }) => Some((window_id, draw_start, [request_layout, prepaint, paint])),
        _ => None,
    }
}

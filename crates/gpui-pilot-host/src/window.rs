//! `PilotWindow`: a platform window with no surface that renders every presented scene
//! offscreen on the GPU and keeps the latest frame, driven by a frame tick on absolute
//! deadlines at the launch refresh rate.

use std::{
    cell::RefCell,
    hash::Hasher,
    rc::{Rc, Weak},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use anyhow::Result;
use futures::channel::{mpsc, oneshot};
use gpui_kit::{
    AnyWindowHandle, BackgroundExecutor, Bounds, Capslock, DevicePixels, DispatchEventResult,
    ForegroundExecutor, GpuSpecs, Modifiers, Pixels, PlatformAtlas, PlatformDisplay,
    PlatformHeadlessRenderer, PlatformInput, PlatformInputHandler, PlatformWindow, Point,
    PromptButton, PromptLevel, RequestFrameOptions, Scene, Size, WindowAppearance,
    WindowBackgroundAppearance, WindowBounds, WindowControlArea, WindowVisibility,
};
use gpui_pilot_protocol::{FrameCost, Recorder};
use image::RgbaImage;
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle,
};
use rustc_hash::FxHasher;

use crate::{
    gpu_stats::{GpuLedger, GpuOutcome},
    phases::PhaseTrace,
};

/// One presented frame: its pixels at device resolution, its position in the window's
/// present order, and how long its present took to render (and read back, when it was read
/// back as it was drawn). Its pixel hash is computed on demand.
#[derive(Clone)]
#[non_exhaustive]
pub struct Frame {
    pub image: Arc<RgbaImage>,
    hash: Arc<OnceLock<u64>>,
    pub seq: u64,
    pub render_time: Duration,
}

impl Frame {
    /// A hash of the frame's pixels, computed on first use and shared by every clone.
    pub fn hash(&self) -> u64 {
        *self.hash.get_or_init(|| {
            // Whole native-endian words first, then the bytes past the last whole word.
            let bytes: &[u8] = self.image.as_raw();
            let mut hasher = FxHasher::default();
            let (words, rest) = bytes.as_chunks::<8>();
            for word in words {
                hasher.write_u64(u64::from_ne_bytes(*word));
            }
            hasher.write(rest);
            hasher.finish()
        })
    }

    #[cfg(test)]
    pub(crate) fn is_hashed(&self) -> bool {
        self.hash.get().is_some()
    }
}

type Callback<T> = Option<Box<T>>;

/// A presented frame rendered on the GPU but not yet read back: a copy of its scene, so the
/// pixels can be rendered again and read once something asks for them.
struct Unread {
    scene: Scene,
    size: Size<DevicePixels>,
    seq: u64,
    render_time: Duration,
}

/// A copy of `scene` that renders to the same pixels; GPUI's own view cache rebuilds scenes
/// the same way.
fn copy_scene(scene: &Scene) -> Scene {
    let mut copy = Scene::default();
    copy.replay(0..scene.len(), scene);
    copy.finish();
    copy
}

struct State {
    handle: AnyWindowHandle,
    bounds: Bounds<Pixels>,
    scale: f32,
    display: Option<Rc<dyn PlatformDisplay>>,
    renderer: Box<dyn PlatformHeadlessRenderer>,
    atlas: Arc<dyn PlatformAtlas>,
    last_frame: Option<Frame>,
    /// The latest present while nothing has asked for its pixels; newer than `last_frame`.
    unread: Option<Unread>,
    readbacks: u64,
    render_error: Option<String>,
    ticks: Vec<mpsc::UnboundedSender<Option<u64>>>,
    last_wake: Option<(Instant, Instant)>,
    /// When the wheel notch being sent is due; the ticker holds a tick while it is overdue.
    notch_due: Option<Instant>,
    /// When the current tick began, so a draw inside it counts the app's work as well.
    tick_started: Option<Instant>,
    recorder: Option<Recorder>,
    /// GPUI's trace, on for as long as `recorder` runs.
    trace: Option<PhaseTrace>,
    /// Which lazy renders the renderer's GPU stats belong to.
    gpu: GpuLedger,
    activated: bool,
    /// The first tick's activation has run; later ticks leave `activated` to `set_active`.
    first_tick_done: bool,
    title: String,
    fullscreen: bool,
    input_handler: Option<PlatformInputHandler>,
    request_frame: Callback<dyn FnMut(RequestFrameOptions)>,
    active_status_change: Callback<dyn FnMut(bool)>,
    should_close: Callback<dyn FnMut() -> bool>,
    close: Callback<dyn FnOnce()>,
    /// GPUI's resize callback, fired by `resize_to` as a compositor's configure would.
    resized: Callback<dyn FnMut(Size<Pixels>, f32)>,
    /// The last pointer position, as of the latest resize; GPUI reads it when it asks after a
    /// resize.
    pointer: Point<Pixels>,
    /// The system appearance the platform launched with.
    appearance: WindowAppearance,
    dialog: Option<(Dialog, oneshot::Sender<usize>)>,
    /// GPUI's accessibility callbacks, called only around an `act` poll's forced frame.
    a11y: Option<gpui_kit::A11yCallbacks>,
    a11y_tree: Option<Rc<gpui_kit::accesskit::TreeUpdate>>,
    a11y_active: bool,
    /// Held on by a recording: `set_a11y(false)` is ignored until `unpin_a11y`.
    a11y_pinned: bool,
}

/// A prompt the app raised through `Window::prompt`, held for the agent to answer.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct Dialog {
    pub level: PromptLevel,
    pub message: String,
    pub detail: Option<String>,
    /// `PromptButton::label()` of each answer, in order.
    pub buttons: Vec<String>,
}

/// A pilot-owned window: GPUI draws into it as into any window, and each draw becomes a
/// `Frame`. Clones share one window.
#[derive(Clone)]
pub struct PilotWindow(Rc<RefCell<State>>);

impl PilotWindow {
    pub(crate) fn new(
        handle: AnyWindowHandle,
        bounds: Bounds<Pixels>,
        scale: f32,
        display: Option<Rc<dyn PlatformDisplay>>,
        renderer: Box<dyn PlatformHeadlessRenderer>,
    ) -> Self {
        let atlas = renderer.sprite_atlas();
        Self(Rc::new(RefCell::new(State {
            handle,
            bounds,
            scale,
            display,
            renderer,
            atlas,
            last_frame: None,
            unread: None,
            readbacks: 0,
            render_error: None,
            ticks: Vec::new(),
            last_wake: None,
            notch_due: None,
            tick_started: None,
            recorder: None,
            trace: None,
            gpu: GpuLedger::new(cfg!(feature = "gpu-stats")),
            activated: false,
            first_tick_done: false,
            title: String::new(),
            fullscreen: false,
            input_handler: None,
            request_frame: None,
            active_status_change: None,
            should_close: None,
            close: None,
            resized: None,
            pointer: Point::default(),
            appearance: WindowAppearance::Dark,
            dialog: None,
            a11y: None,
            a11y_tree: None,
            a11y_active: false,
            a11y_pinned: false,
        })))
    }

    pub(crate) fn set_appearance(&self, appearance: WindowAppearance) {
        self.0.borrow_mut().appearance = appearance;
    }

    pub(crate) fn downgrade(&self) -> WeakWindow {
        WeakWindow(Rc::downgrade(&self.0))
    }

    /// Ticks the window on deadlines `t0 + n / refresh_hz`, as a compositor's frame clock
    /// would, until GPUI drops it; a tick that overruns skips the deadlines it missed. Only a
    /// weak reference survives each wait, so the ticker never keeps a closed window alive.
    pub(crate) fn start_ticker(
        &self,
        foreground: &ForegroundExecutor,
        timers: BackgroundExecutor,
        refresh_hz: u32,
    ) {
        let weak = self.downgrade();
        let t0 = Instant::now();
        foreground
            .spawn(async move {
                let mut n = 1;
                loop {
                    let deadline = t0 + deadline_offset(n, refresh_hz);
                    let now = Instant::now();
                    if deadline > now {
                        timers.timer(deadline - now).await;
                    }
                    let Some(mut window) = weak.upgrade() else {
                        break;
                    };
                    let woke = Instant::now();
                    window.0.borrow_mut().last_wake = Some((deadline, woke));
                    // Wheel events queued before a vblank reach a real client before its frame
                    // callback, so a notch already due goes out first; its sender's wake can lag
                    // the frame clock's by milliseconds. The bound keeps a stuck sender harmless.
                    while window.notch_overdue() && woke.elapsed() < NOTCH_HOLD {
                        drop(window);
                        timers.timer(NOTCH_POLL).await;
                        let Some(again) = weak.upgrade() else {
                            return;
                        };
                        window = again;
                    }
                    window.tick();
                    n = next_deadline(n, t0.elapsed(), refresh_hz);
                }
            })
            .detach();
    }

    /// The ticker's latest wake: the deadline it waited for and when it woke.
    pub fn last_wake(&self) -> Option<(Instant, Instant)> {
        self.0.borrow().last_wake
    }

    /// Calls `f` with the input handler GPUI installed for the focused element, as a platform's
    /// input-method client does, and puts it back (over any handler installed meanwhile);
    /// `None` when nothing focused takes text. Call it outside any GPUI update: inside one the
    /// handler's calls do nothing.
    pub fn with_input_handler<R>(
        &self,
        f: impl FnOnce(&mut PlatformInputHandler) -> R,
    ) -> Option<R> {
        // Taken in its own statement: the kit's handler calls back into this window, so no
        // borrow may be held while `f` runs.
        let taken = self.0.borrow_mut().input_handler.take();
        let mut handler = taken?;
        let result = f(&mut handler);
        self.0.borrow_mut().input_handler = Some(handler);
        Some(result)
    }

    /// Gives the window keyboard focus or takes it away, as a compositor's `wl_keyboard`
    /// enter or leave does: GPUI's active-status callback runs at once. Call it outside any
    /// GPUI update.
    pub fn set_active(&self, active: bool) {
        let callback = {
            let mut state = self.0.borrow_mut();
            state.activated = active;
            state.active_status_change.take()
        };
        if let Some(mut callback) = callback {
            callback(active);
            self.0.borrow_mut().active_status_change = Some(callback);
        }
    }

    /// Whether the window has keyboard focus (what `is_active` reports to GPUI).
    pub fn active(&self) -> bool {
        self.0.borrow().activated
    }

    /// The prompt waiting for an answer, if any.
    pub fn pending_dialog(&self) -> Option<Dialog> {
        self.0
            .borrow()
            .dialog
            .as_ref()
            .map(|(dialog, _)| dialog.clone())
    }

    /// Sends `index` to the app and clears the dialog; false (dialog kept) when none waits or
    /// `index` is out of range.
    pub fn answer_dialog(&self, index: usize) -> bool {
        let mut state = self.0.borrow_mut();
        if state
            .dialog
            .as_ref()
            .is_none_or(|(dialog, _)| index >= dialog.buttons.len())
        {
            return false;
        }
        let (_, sender) = state.dialog.take().expect("checked above");
        // The app may have dropped its receiver; the answer is then moot, not an error.
        sender.send(index).ok();
        true
    }

    /// Asks the app whether the window may close, as a compositor's close request would: its
    /// should-close callback decides, and without one the window agrees. Call it outside any
    /// GPUI update, since the callback updates the window itself.
    pub(crate) fn should_close(&self) -> bool {
        // Taken out first: the app's handler may prompt, which borrows this state.
        let Some(mut callback) = self.0.borrow_mut().should_close.take() else {
            return true;
        };
        let agreed = callback();
        self.0.borrow_mut().should_close.get_or_insert(callback);
        agreed
    }

    /// Runs GPUI's close callback once, which removes the window; false when it already ran
    /// or GPUI never registered one. Call it outside any GPUI update.
    pub(crate) fn close(&self) -> bool {
        // A recording ends with its window, so its trace ends here even when no callback runs.
        let trace = self.0.borrow_mut().trace.take();
        if let Some(trace) = trace {
            trace.end();
        }
        let Some(callback) = self.0.borrow_mut().close.take() else {
            return false;
        };
        callback();
        // A pinned window still has GPUI's flag on; turn it off, or a frame drawn before GPUI
        // removes the window would store a tree again. Taken out first, as in `set_a11y`.
        let (callbacks, active) = {
            let mut state = self.0.borrow_mut();
            state.a11y_pinned = false;
            (state.a11y.take(), std::mem::take(&mut state.a11y_active))
        };
        if let Some(callbacks) = callbacks
            && active
        {
            (callbacks.deactivation)();
        }
        self.0.borrow_mut().a11y_tree = None;
        true
    }

    /// Gives the window the content `size` and tells GPUI, which lays out and draws at the new
    /// size on the next frame. GPUI re-reads the pointer then, so `pointer` (where GPUI last
    /// saw it) keeps it in place. Call it outside any GPUI update, since the callback updates
    /// the window itself.
    pub(crate) fn resize_to(&self, size: Size<Pixels>, pointer: Point<Pixels>) {
        let scale = {
            let mut state = self.0.borrow_mut();
            state.bounds.size = size;
            state.pointer = pointer;
            state.scale
        };
        let Some(mut callback) = self.0.borrow_mut().resized.take() else {
            return;
        };
        callback(size, scale);
        self.0.borrow_mut().resized.get_or_insert(callback);
    }

    /// GPUI's latest accessibility tree for this window; `None` before the first one, after
    /// the window closed, or when the app disabled accessibility.
    pub fn a11y_tree(&self) -> Option<Rc<gpui_kit::accesskit::TreeUpdate>> {
        self.0.borrow().a11y_tree.clone()
    }

    /// Whether GPUI's accessibility is active for this window, as the pilot last set it.
    pub fn is_a11y_active(&self) -> bool {
        self.0.borrow().a11y_active
    }

    /// Turns GPUI's accessibility on or off; the flag applies from the next frame. Off also
    /// drops the stored tree, so a stale tree is never ranked against newer snapshots. The
    /// callbacks are taken out first, so no borrow is held while GPUI runs them.
    pub(crate) fn set_a11y(&self, active: bool) {
        // A pinned window keeps its tree: an act scope's turn-off must not end a recording's a11y.
        if !active && self.0.borrow().a11y_pinned {
            return;
        }
        let Some(callbacks) = self.0.borrow_mut().a11y.take() else {
            return;
        };
        if active {
            let _ = (callbacks.activation)();
        } else {
            (callbacks.deactivation)();
        }
        let mut state = self.0.borrow_mut();
        state.a11y = Some(callbacks);
        state.a11y_active = active;
        if !active {
            state.a11y_tree = None;
        }
    }

    /// Turns accessibility on and holds it: `set_a11y(false)` is ignored until `unpin_a11y`.
    pub(crate) fn pin_a11y(&self) {
        self.0.borrow_mut().a11y_pinned = true;
        self.set_a11y(true);
    }

    /// Releases the pin and turns accessibility off; a no-op when not pinned.
    pub(crate) fn unpin_a11y(&self) {
        if !std::mem::take(&mut self.0.borrow_mut().a11y_pinned) {
            return;
        }
        self.set_a11y(false);
    }

    /// Test hook: tests that read `a11y_tree` after settling activate it first.
    #[doc(hidden)]
    pub fn set_a11y_active(&self, active: bool) {
        self.set_a11y(active);
    }

    pub fn handle(&self) -> AnyWindowHandle {
        self.0.borrow().handle
    }

    /// Test seam: drains the renderer's GPU stats directly, bypassing the pilot's bookkeeping.
    #[doc(hidden)]
    pub fn take_gpu_stats(&self) -> anyhow::Result<gpui_kit::GpuStats> {
        self.0.borrow_mut().renderer.take_gpu_stats()
    }

    /// Whether a failed render or an implausible count stopped this window measuring GPU stats.
    #[cfg(test)]
    pub(crate) fn gpu_poisoned(&self) -> bool {
        self.0.borrow().gpu.poisoned()
    }

    /// Test seam: measures as a host built with or without `gpu-stats` would.
    #[cfg(test)]
    pub(crate) fn set_gpu_measuring(&self, measuring: bool) {
        self.0.borrow_mut().gpu = GpuLedger::new(measuring);
    }

    /// The most recently presented frame, read back from the GPU first if nothing has read it
    /// yet; `None` before the first present. A failed readback is an error, also kept in
    /// `render_error`, because the previous frame is no longer the latest.
    pub fn last_frame(&self) -> Result<Option<Frame>, String> {
        let mut state = self.0.borrow_mut();
        if let Some(unread) = state.unread.take() {
            // The readback renders the copied scene again, assuming the atlas still holds the
            // tiles it was drawn with.
            match state
                .renderer
                .render_scene_to_image(&unread.scene, unread.size)
            {
                Ok(image) => {
                    state.readbacks += 1;
                    let State { renderer, gpu, .. } = &mut *state;
                    gpu.read_back(|| renderer.take_gpu_stats());
                    state.last_frame = Some(Frame {
                        image: Arc::new(image),
                        hash: Arc::default(),
                        seq: unread.seq,
                        render_time: unread.render_time,
                    });
                }
                Err(error) => {
                    let error = format!("{error:#}");
                    state.render_error = Some(error.clone());
                    return Err(error);
                }
            }
        }
        Ok(state.last_frame.clone())
    }

    /// How many frames have been read back from the GPU to the CPU.
    pub fn readbacks(&self) -> u64 {
        self.0.borrow().readbacks
    }

    /// Why the latest present failed to render, until a later present succeeds.
    pub fn render_error(&self) -> Option<String> {
        self.0.borrow().render_error.clone()
    }

    /// Starts recording into `recorder`; false (unchanged) when a recording is running.
    pub fn start_recording(&self, recorder: Recorder) -> bool {
        let mut state = self.0.borrow_mut();
        if state.recorder.is_some() {
            return false;
        }
        state.recorder = Some(recorder);
        state.trace = Some(PhaseTrace::start());
        let State { renderer, gpu, .. } = &mut *state;
        gpu.start(|| renderer.take_gpu_stats());
        true
    }

    /// Whether a recording is running.
    pub fn is_recording(&self) -> bool {
        self.0.borrow().recorder.is_some()
    }

    /// Ends the running recording and hands it back, with its lazy frames' GPU costs.
    pub fn stop_recording(&self) -> Option<Recorder> {
        let (mut recorder, trace) = {
            let mut state = self.0.borrow_mut();
            (state.recorder.take(), state.trace.take())
        };
        if let Some(recorder) = recorder.as_mut() {
            let mut state = self.0.borrow_mut();
            let State { renderer, gpu, .. } = &mut *state;
            match gpu.stop(|| renderer.take_gpu_stats()) {
                GpuOutcome::Costs(costs) => {
                    for (stamp, cost) in costs {
                        recorder.set_gpu(stamp, cost);
                    }
                }
                GpuOutcome::Warn(warning) => recorder.warn_gpu(warning),
                GpuOutcome::Nothing => {}
            }
        }
        if let Some(trace) = trace {
            trace.end();
        }
        recorder
    }

    /// Marks when the next wheel notch is due, or `None` once the last is sent.
    pub fn set_notch_due(&self, due: Option<Instant>) {
        self.0.borrow_mut().notch_due = due;
    }

    fn notch_overdue(&self) -> bool {
        self.0
            .borrow()
            .notch_due
            .is_some_and(|due| due <= Instant::now())
    }

    /// Stamps one notch into the running recording, if any.
    pub fn record_notch(&self, scheduled: Instant, sent: Instant) {
        if let Some(recorder) = self.0.borrow_mut().recorder.as_mut() {
            recorder.notch(scheduled, sent);
        }
    }

    /// Every tick sends `Some(hash)` if it presented a frame, else `None`.
    pub fn ticks(&self) -> mpsc::UnboundedReceiver<Option<u64>> {
        let (tx, rx) = mpsc::unbounded();
        self.0.borrow_mut().ticks.push(tx);
        rx
    }

    /// Delivers one frame request, as a compositor's frame callback would, then tells every
    /// `ticks` subscriber whether it presented. The first tick also reports the window active once,
    /// since GPUI throttles inactive windows. No borrow is held across a callback, because the
    /// frame callback re-enters `draw`. A new frame is hashed only while a subscriber listens.
    pub fn tick(&self) {
        let before = self.last_seq();
        self.0.borrow_mut().tick_started = Some(Instant::now());
        self.deliver_frame_request();
        {
            let mut state = self.0.borrow_mut();
            state.tick_started = None;
            state.ticks.retain(|tx| !tx.is_closed());
            if state.ticks.is_empty() {
                return;
            }
        }
        // A failed readback counts as no new frame; its `render_error` keeps settle unsure.
        let drawn = self
            .last_frame()
            .ok()
            .flatten()
            .filter(|frame| Some(frame.seq) != before)
            .map(|frame| frame.hash());
        self.0
            .borrow_mut()
            .ticks
            .retain(|tx| tx.unbounded_send(drawn).is_ok());
    }

    fn last_seq(&self) -> Option<u64> {
        let state = self.0.borrow();
        match &state.unread {
            Some(unread) => Some(unread.seq),
            None => state.last_frame.as_ref().map(|frame| frame.seq),
        }
    }

    fn deliver_frame_request(&self) {
        // One-shot: a later tick that re-activated would undo `set_active(false)`.
        let first = !std::mem::replace(&mut self.0.borrow_mut().first_tick_done, true);
        if first && !self.active() {
            self.set_active(true);
        }
        let Some(mut request_frame) = self.0.borrow_mut().request_frame.take() else {
            return;
        };
        request_frame(RequestFrameOptions::default());
        self.0.borrow_mut().request_frame = Some(request_frame);
    }
}

// How long a tick waits for an overdue notch, and how often it looks again.
const NOTCH_HOLD: Duration = Duration::from_millis(20);
const NOTCH_POLL: Duration = Duration::from_micros(250);

/// Offset of deadline `n` from the ticker's start, in whole nanoseconds so the grid never drifts.
fn deadline_offset(n: u64, refresh_hz: u32) -> Duration {
    Duration::from_nanos(n * 1_000_000_000 / u64::from(refresh_hz))
}

/// Index of the first deadline strictly after `elapsed`, never below `served + 1`;
/// deadline n is at t0 + n * 1e9 / refresh_hz ns.
pub(crate) fn next_deadline(served: u64, elapsed: Duration, refresh_hz: u32) -> u64 {
    let mut next = served + 1;
    while deadline_offset(next, refresh_hz) <= elapsed {
        next += 1;
    }
    next
}

/// A window reference that does not keep the window open.
pub(crate) struct WeakWindow(Weak<RefCell<State>>);

impl WeakWindow {
    pub(crate) fn upgrade(&self) -> Option<PilotWindow> {
        self.0.upgrade().map(PilotWindow)
    }
}

impl HasWindowHandle for PilotWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        Err(HandleError::NotSupported)
    }
}

impl HasDisplayHandle for PilotWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Err(HandleError::NotSupported)
    }
}

impl PlatformWindow for PilotWindow {
    /// Keeps GPUI's accessibility callbacks but leaves it inactive: an active frame that
    /// opens a kit menu trips gpui-pre's debug `set_focus` assert, so only `act` turns it on.
    fn a11y_init(&self, callbacks: gpui_kit::A11yCallbacks) {
        self.0.borrow_mut().a11y = Some(callbacks);
    }

    /// Runs inside GPUI's draw, so it only swaps the stored tree and never calls back.
    fn a11y_tree_update(&self, update: gpui_kit::accesskit::TreeUpdate) {
        self.0.borrow_mut().a11y_tree = Some(Rc::new(update));
    }

    fn bounds(&self) -> Bounds<Pixels> {
        self.0.borrow().bounds
    }

    fn is_maximized(&self) -> bool {
        false
    }

    fn window_bounds(&self) -> WindowBounds {
        WindowBounds::Windowed(self.bounds())
    }

    fn content_size(&self) -> Size<Pixels> {
        self.bounds().size
    }

    fn resize(&mut self, size: Size<Pixels>) {
        self.0.borrow_mut().bounds.size = size;
    }

    fn scale_factor(&self) -> f32 {
        self.0.borrow().scale
    }

    fn appearance(&self) -> WindowAppearance {
        self.0.borrow().appearance
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        self.0.borrow().display.clone()
    }

    fn mouse_position(&self) -> Point<Pixels> {
        self.0.borrow().pointer
    }

    fn modifiers(&self) -> Modifiers {
        Modifiers::default()
    }

    fn capslock(&self) -> Capslock {
        Capslock::default()
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        self.0.borrow_mut().input_handler = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.0.borrow_mut().input_handler.take()
    }

    // The prompt is held for the agent instead of drawn; GPUI's fallback never builds.
    fn prompt(
        &self,
        level: PromptLevel,
        msg: &str,
        detail: Option<&str>,
        answers: &[PromptButton],
    ) -> Option<oneshot::Receiver<usize>> {
        let (sender, receiver) = oneshot::channel();
        let dialog = Dialog {
            level,
            message: msg.to_owned(),
            detail: detail.map(str::to_owned),
            buttons: answers.iter().map(|a| a.label().to_string()).collect(),
        };
        // A newer prompt replaces an unanswered one; dropping its sender cancels the app's await.
        self.0.borrow_mut().dialog = Some((dialog, sender));
        Some(receiver)
    }

    // Activation is delivered by the first tick, outside any GPUI update.
    fn activate(&self) {}

    fn is_active(&self) -> bool {
        self.0.borrow().activated
    }

    fn visibility(&self) -> WindowVisibility {
        WindowVisibility::Visible
    }

    fn is_hovered(&self) -> bool {
        false
    }

    fn background_appearance(&self) -> WindowBackgroundAppearance {
        WindowBackgroundAppearance::Opaque
    }

    fn set_title(&mut self, title: &str) {
        self.0.borrow_mut().title = title.to_owned();
    }

    fn get_title(&self) -> String {
        self.0.borrow().title.clone()
    }

    fn set_background_appearance(&self, _background: WindowBackgroundAppearance) {}

    fn minimize(&self) {}

    fn zoom(&self) {}

    fn toggle_fullscreen(&self) {
        let mut state = self.0.borrow_mut();
        state.fullscreen = !state.fullscreen;
    }

    fn is_fullscreen(&self) -> bool {
        self.0.borrow().fullscreen
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        self.0.borrow_mut().request_frame = Some(callback);
    }

    // The pilot dispatches input through `Window` and never moves or hovers the window from
    // outside, so these callbacks are never fired; `resize_to` fires `on_resize`.
    fn on_input(&self, _callback: Box<dyn FnMut(PlatformInput) -> DispatchEventResult>) {}

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.borrow_mut().active_status_change = Some(callback);
    }

    fn on_visibility_change(&self, _callback: Box<dyn FnMut(WindowVisibility)>) {}

    fn on_hover_status_change(&self, _callback: Box<dyn FnMut(bool)>) {}

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.0.borrow_mut().resized = Some(callback);
    }

    fn on_moved(&self, _callback: Box<dyn FnMut()>) {}

    // A pilot window stays on the platform's one display, which never changes.
    fn on_display_changed(&self, _callback: Box<dyn FnMut()>) {}

    // Kept for `should_close` and `close`, which the executor calls on a window close request.
    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        self.0.borrow_mut().should_close = Some(callback);
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.0.borrow_mut().close = Some(callback);
    }

    fn on_hit_test_window_control(&self, _callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
    }

    fn on_appearance_changed(&self, _callback: Box<dyn FnMut()>) {}

    // A present becomes a frame, rendered on the GPU as a real present would be. Its pixels
    // are read back at once only while a tick subscriber will hash them; otherwise the scene
    // is kept and `last_frame` reads it back on demand, so a frame nobody looks at costs no
    // GPU wait. A render error keeps the previous frame, so the agent sees the last good
    // pixels rather than none, and is kept so settle does not trust them. A running recording
    // stamps each good frame with the work since its tick began, GPUI's draw phases when GPUI
    // drew within that tick and, when it did not read back, the render submit within it.
    fn draw(&self, scene: &Scene) {
        let seq = self.last_seq().map_or(1, |seq| seq + 1);
        let mut state = self.0.borrow_mut();
        let size = state.bounds.size.to_device_pixels(state.scale);
        let watched = state.ticks.iter().any(|tx| !tx.is_closed());
        // A poisoned window renders with readback only: a lazy render's query might never resolve.
        let lazy = !watched && !state.gpu.poisoned();
        let started = Instant::now();
        let rendered = if lazy {
            state.renderer.render_scene(scene, size).map(|()| None)
        } else {
            state.renderer.render_scene_to_image(scene, size).map(Some)
        };
        let image = match rendered {
            Ok(image) => image,
            Err(error) => {
                let error = format!("{error:#}");
                if lazy {
                    state.gpu.render_failed(&error);
                }
                state.render_error = Some(error);
                return;
            }
        };
        state.render_error = None;
        let render_time = started.elapsed();
        // Only a lazy render is a submit alone; a readback also waited on the GPU.
        let render = image.is_none().then_some(render_time);
        // The frame is stamped before pilot copies the scene, a cost the app never pays.
        let now = Instant::now();
        let since = state.tick_started.unwrap_or(started);
        let work = now - since;
        // Drained on every present, found or not, so stale events never pile up; only a draw
        // GPUI made within this tick describes this frame.
        let window_id = state.handle.window_id();
        let phases = state
            .trace
            .as_mut()
            .and_then(|trace| trace.phases_since(window_id, since));
        let mut stamp = None;
        if let Some(recorder) = state.recorder.as_mut() {
            let index = recorder.stamped();
            recorder.frame(now, Some(FrameCost::new(work, render).with_phases(phases)));
            stamp = (recorder.stamped() > index).then_some(index);
        }
        // After the stamp, so a drain at truncation or every 64 frames never lands in `work`.
        let State { renderer, gpu, .. } = &mut *state;
        match image {
            Some(_) => gpu.read_back(|| renderer.take_gpu_stats()),
            None => {
                let pixels = size.width.0 as u64 * size.height.0 as u64;
                gpu.rendered(stamp, pixels, || renderer.take_gpu_stats());
            }
        }
        match image {
            Some(image) => {
                state.readbacks += 1;
                state.unread = None;
                state.last_frame = Some(Frame {
                    image: Arc::new(image),
                    hash: Arc::default(),
                    seq,
                    render_time,
                });
            }
            None => {
                state.unread = Some(Unread {
                    scene: copy_scene(scene),
                    size,
                    seq,
                    render_time,
                });
            }
        }
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.0.borrow().atlas.clone()
    }

    fn is_subpixel_rendering_supported(&self) -> bool {
        false
    }

    fn update_ime_position(&self, _bounds: Bounds<Pixels>) {}

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        None
    }

    fn render_to_image(&self, scene: &Scene) -> Result<RgbaImage> {
        let mut state = self.0.borrow_mut();
        let size = state.bounds.size.to_device_pixels(state.scale);
        let image = state.renderer.render_scene_to_image(scene, size)?;
        let State { renderer, gpu, .. } = &mut *state;
        gpu.read_back(|| renderer.take_gpu_stats());
        Ok(image)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{borrow::Cow, cell::Cell, rc::Rc};

    use anyhow::anyhow;
    use gpui_kit::{
        AtlasKey, AtlasTextureId, AtlasTile, DevicePixels, WindowHandle, WindowId, point, px, size,
    };

    use super::*;

    /// A renderer whose GPU work always fails.
    struct Failing(Arc<dyn PlatformAtlas>);

    impl PlatformHeadlessRenderer for Failing {
        fn render_scene_to_image(&mut self, _: &Scene, _: Size<DevicePixels>) -> Result<RgbaImage> {
            Err(anyhow!("device lost"))
        }
        fn render_scene(&mut self, _: &Scene, _: Size<DevicePixels>) -> Result<()> {
            Err(anyhow!("device lost"))
        }
        fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
            self.0.clone()
        }
    }

    struct NoAtlas;

    impl PlatformAtlas for NoAtlas {
        fn get_or_insert_with<'a>(
            &self,
            _: AtlasKey,
            _: &mut dyn FnMut() -> Result<Option<(Size<DevicePixels>, Cow<'a, [u8]>)>>,
        ) -> Result<Option<AtlasTile>> {
            Ok(None)
        }
        fn remove(&self, _: &AtlasKey) {}
        fn remove_where(&self, _: &mut dyn FnMut(&AtlasKey) -> bool) {}
        fn texture_bytes(&self, _: AtlasTextureId) -> usize {
            0
        }
    }

    #[test]
    fn a_failed_render_is_reported_and_keeps_no_frame() {
        let handle = WindowHandle::<gpui_kit::ExternalPaths>::new(WindowId::from(1)).into();
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(8.), px(8.)));
        let renderer = Box::new(Failing(Arc::new(NoAtlas)));
        let window = PilotWindow::new(handle, bounds, 1.0, None, renderer);
        window.draw(&Scene::default());
        assert!(window.last_frame().unwrap().is_none());
        assert_eq!(window.render_error().as_deref(), Some("device lost"));
    }

    #[test]
    fn the_next_deadline_skips_every_missed_one_and_never_queues() {
        use super::next_deadline;
        let ms = Duration::from_millis;
        // On time: the next deadline is the following one.
        assert_eq!(next_deadline(1, ms(3), 144), 2);
        assert_eq!(next_deadline(0, Duration::ZERO, 60), 1);
        // A 20 ms draw at 144 Hz (period 6.944 ms) misses deadline 2 (13.889 ms).
        assert_eq!(next_deadline(1, ms(20), 144), 3);
        // Exactly on a deadline counts as missed: 50 ms is deadline 3 at 60 Hz.
        assert_eq!(next_deadline(1, ms(50), 60), 4);
        // A stall of a whole second resumes on the grid, not 240 ticks behind it.
        assert_eq!(next_deadline(5, Duration::from_secs(1) + ms(1), 240), 241);
    }

    /// A renderer that paints every pixel the grey level in its shared cell.
    struct Solid(Arc<dyn PlatformAtlas>, Rc<Cell<u8>>);

    impl PlatformHeadlessRenderer for Solid {
        fn render_scene_to_image(
            &mut self,
            _: &Scene,
            size: Size<DevicePixels>,
        ) -> Result<RgbaImage> {
            let level = self.1.get();
            let (w, h) = (size.width.0 as u32, size.height.0 as u32);
            Ok(RgbaImage::from_pixel(
                w,
                h,
                image::Rgba([level, level, level, 255]),
            ))
        }
        fn render_scene(&mut self, _: &Scene, _: Size<DevicePixels>) -> Result<()> {
            Ok(())
        }
        fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
            self.0.clone()
        }
    }

    /// A renderer that paints every pixel black except the last, whose grey level is in its
    /// shared cell.
    struct LastPixel(Arc<dyn PlatformAtlas>, Rc<Cell<u8>>);

    impl PlatformHeadlessRenderer for LastPixel {
        fn render_scene_to_image(
            &mut self,
            _: &Scene,
            size: Size<DevicePixels>,
        ) -> Result<RgbaImage> {
            let level = self.1.get();
            let (w, h) = (size.width.0 as u32, size.height.0 as u32);
            let mut image = RgbaImage::from_pixel(w, h, image::Rgba([0, 0, 0, 255]));
            image.put_pixel(w - 1, h - 1, image::Rgba([level, level, level, 255]));
            Ok(image)
        }
        fn render_scene(&mut self, _: &Scene, _: Size<DevicePixels>) -> Result<()> {
            Ok(())
        }
        fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
            self.0.clone()
        }
    }

    /// A renderer whose GPU render always succeeds but whose readback fails while its shared
    /// cell is set.
    struct FlakyReadback(Arc<dyn PlatformAtlas>, Rc<Cell<bool>>);

    impl PlatformHeadlessRenderer for FlakyReadback {
        fn render_scene_to_image(
            &mut self,
            _: &Scene,
            size: Size<DevicePixels>,
        ) -> Result<RgbaImage> {
            if self.1.get() {
                return Err(anyhow!("readback lost"));
            }
            let (w, h) = (size.width.0 as u32, size.height.0 as u32);
            Ok(RgbaImage::from_pixel(w, h, image::Rgba([9, 9, 9, 255])))
        }
        fn render_scene(&mut self, _: &Scene, _: Size<DevicePixels>) -> Result<()> {
            Ok(())
        }
        fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
            self.0.clone()
        }
    }

    /// A 4 by 4 window painted by `FlakyReadback`.
    pub(crate) fn flaky_readback_window(failing: Rc<Cell<bool>>) -> PilotWindow {
        let handle = WindowHandle::<gpui_kit::ExternalPaths>::new(WindowId::from(1)).into();
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(4.), px(4.)));
        let renderer = Box::new(FlakyReadback(Arc::new(NoAtlas), failing));
        PilotWindow::new(handle, bounds, 1.0, None, renderer)
    }

    /// A window of `w` by `h` logical pixels at scale 1 painted by `Solid`.
    pub(super) fn solid_window(level: Rc<Cell<u8>>, w: f32, h: f32) -> PilotWindow {
        let handle = WindowHandle::<gpui_kit::ExternalPaths>::new(WindowId::from(1)).into();
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(w), px(h)));
        PilotWindow::new(
            handle,
            bounds,
            1.0,
            None,
            Box::new(Solid(Arc::new(NoAtlas), level)),
        )
    }

    #[test]
    fn a_frame_hashes_its_pixels_only_when_asked() {
        let level = Rc::new(Cell::new(10));
        // 8 by 9 pixels is 288 bytes, a whole number of u64 words.
        let window = solid_window(level.clone(), 8., 9.);
        window.draw(&Scene::default());
        let first = window.last_frame().unwrap().expect("a frame");
        assert!(!first.is_hashed(), "drawing alone hashes nothing");
        window.draw(&Scene::default());
        assert_eq!(
            window.last_frame().unwrap().unwrap().hash(),
            first.hash(),
            "equal pixels"
        );
        assert!(first.is_hashed());
        level.set(11);
        window.draw(&Scene::default());
        assert_ne!(window.last_frame().unwrap().unwrap().hash(), first.hash());
    }

    #[test]
    fn bytes_past_the_last_whole_word_still_count() {
        // 3 by 1 pixels is 12 bytes: one word and a 4-byte remainder, which holds exactly the
        // last pixel, the only one that changes.
        let level = Rc::new(Cell::new(10));
        let handle = WindowHandle::<gpui_kit::ExternalPaths>::new(WindowId::from(1)).into();
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(3.), px(1.)));
        let renderer = Box::new(LastPixel(Arc::new(NoAtlas), level.clone()));
        let window = PilotWindow::new(handle, bounds, 1.0, None, renderer);
        window.draw(&Scene::default());
        let first = window.last_frame().unwrap().expect("a frame").hash();
        window.draw(&Scene::default());
        assert_eq!(window.last_frame().unwrap().unwrap().hash(), first);
        level.set(12);
        window.draw(&Scene::default());
        assert_ne!(window.last_frame().unwrap().unwrap().hash(), first);
    }

    /// A renderer that paints every pixel the grey level `scene.len()`, so the pixels show
    /// which scene was rendered, and counts what it was asked to do.
    #[derive(Default)]
    struct Counts {
        renders: Cell<u32>,
        readbacks: Cell<u32>,
    }

    struct SceneLevel(Arc<dyn PlatformAtlas>, Rc<Counts>);

    impl PlatformHeadlessRenderer for SceneLevel {
        fn render_scene_to_image(
            &mut self,
            scene: &Scene,
            size: Size<DevicePixels>,
        ) -> Result<RgbaImage> {
            self.1.readbacks.set(self.1.readbacks.get() + 1);
            let level = scene.len() as u8;
            let (w, h) = (size.width.0 as u32, size.height.0 as u32);
            Ok(RgbaImage::from_pixel(
                w,
                h,
                image::Rgba([level, level, level, 255]),
            ))
        }
        fn render_scene(&mut self, _: &Scene, _: Size<DevicePixels>) -> Result<()> {
            self.1.renders.set(self.1.renders.get() + 1);
            Ok(())
        }
        fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
            self.0.clone()
        }
    }

    fn counting_window() -> (PilotWindow, Rc<Counts>) {
        let counts = Rc::new(Counts::default());
        let handle = WindowHandle::<gpui_kit::ExternalPaths>::new(WindowId::from(1)).into();
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(4.), px(4.)));
        let renderer = Box::new(SceneLevel(Arc::new(NoAtlas), counts.clone()));
        (
            PilotWindow::new(handle, bounds, 1.0, None, renderer),
            counts,
        )
    }

    /// A scene of `layers` empty layers: `2 * layers` paint operations.
    fn scene_of(layers: usize) -> Scene {
        let mut scene = Scene::default();
        for _ in 0..layers {
            scene.push_layer();
            scene.pop_layer();
        }
        scene
    }

    #[test]
    fn draws_nobody_watches_render_without_reading_back() {
        let (window, counts) = counting_window();
        for layers in 1..=3 {
            window.draw(&scene_of(layers));
        }
        assert_eq!(counts.renders.get(), 3);
        assert_eq!(counts.readbacks.get(), 0);
        assert_eq!(window.readbacks(), 0);
    }

    #[test]
    fn the_latest_unread_frame_is_read_back_once_on_demand() {
        let (window, counts) = counting_window();
        for layers in 1..=3 {
            window.draw(&scene_of(layers));
        }
        let frame = window.last_frame().unwrap().expect("a frame");
        assert_eq!(frame.seq, 3);
        assert_eq!(
            frame.image.get_pixel(0, 0).0,
            [6, 6, 6, 255],
            "the third scene"
        );
        assert_eq!(
            window.last_frame().unwrap().expect("a frame").hash(),
            frame.hash()
        );
        assert_eq!(counts.readbacks.get(), 1);
        assert_eq!(window.readbacks(), 1);
    }

    #[test]
    fn a_watched_window_reads_each_draw_back() {
        let (window, counts) = counting_window();
        let _watcher = window.ticks();
        window.draw(&scene_of(1));
        window.draw(&scene_of(2));
        assert_eq!(counts.readbacks.get(), 2);
        assert_eq!(
            window
                .last_frame()
                .unwrap()
                .expect("a frame")
                .image
                .get_pixel(0, 0)
                .0[0],
            4
        );
        assert_eq!(
            counts.readbacks.get(),
            2,
            "the drawn frame was already read"
        );
    }

    #[test]
    fn a_recording_window_stamps_each_draw_with_its_work() {
        use gpui_pilot_protocol::Recorder;
        let window = solid_window(Rc::new(Cell::new(1)), 8., 9.);
        assert!(window.start_recording(Recorder::new(Instant::now(), 60_000, 100)));
        assert!(!window.start_recording(Recorder::new(Instant::now(), 60_000, 100)));
        window.draw(&Scene::default());
        window.draw(&Scene::default());
        let report = window
            .stop_recording()
            .expect("recording")
            .finish(Instant::now(), None);
        assert_eq!(report.frames, 2);
        assert_eq!(report.work.expect("headless work").count, 2);
        assert_eq!(report.render.expect("an unwatched render").count, 2);
        // `Solid` keeps the trait's default `take_gpu_stats`, which answers unsupported.
        let unmeasured = if cfg!(feature = "gpu-stats") {
            "gpu_stats_unsupported"
        } else {
            "gpu_stats_off"
        };
        assert_eq!(report.warnings, [unmeasured]);
        assert!(window.stop_recording().is_none());
    }

    #[test]
    fn a_present_gpui_did_not_draw_records_no_phases() {
        use gpui_pilot_protocol::Recorder;
        let window = solid_window(Rc::new(Cell::new(1)), 8., 9.);
        assert!(window.start_recording(Recorder::new(Instant::now(), 60_000, 100)));
        window.draw(&Scene::default());
        let recorder = window.stop_recording().expect("recording");
        assert_eq!(recorder.frame_costs().len(), 1);
        assert_eq!(recorder.finish(Instant::now(), None).phases, None);
    }

    #[test]
    fn a_recorded_draw_that_reads_back_has_no_render_and_says_so() {
        use gpui_pilot_protocol::Recorder;
        let (window, _) = counting_window();
        let _watcher = window.ticks();
        assert!(window.start_recording(Recorder::new(Instant::now(), 60_000, 100)));
        window.draw(&scene_of(1));
        let report = window
            .stop_recording()
            .expect("recording")
            .finish(Instant::now(), None);
        assert_eq!((report.frames, report.render), (1, None));
        assert_eq!(report.warnings, ["readback_in_work"]);
    }

    #[test]
    fn pilots_scene_copy_is_not_part_of_a_frames_work() {
        use gpui_pilot_protocol::Recorder;
        // A scene big enough that copying it takes far longer than the stamps around it.
        let scene = scene_of(200_000);
        let copying = Instant::now();
        drop(copy_scene(&scene));
        let copy_ms = copying.elapsed().as_secs_f64() * 1e3;
        let (window, _) = counting_window();
        assert!(window.start_recording(Recorder::new(Instant::now(), 60_000, 100)));
        window.draw(&scene);
        let report = window
            .stop_recording()
            .expect("recording")
            .finish(Instant::now(), None);
        let (work, render) = (report.work.unwrap(), report.render.unwrap());
        assert!(
            work.max_ms - render.max_ms < copy_ms / 2.0,
            "work {} ms, render {} ms, a copy {copy_ms} ms",
            work.max_ms,
            render.max_ms
        );
    }

    #[test]
    fn a_pinned_window_keeps_a11y_through_scopes_until_unpinned_or_closed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let window = solid_window(Rc::new(Cell::new(1)), 8., 9.);
        let deactivations = Arc::new(AtomicUsize::new(0));
        let counted = deactivations.clone();
        window.a11y_init(gpui_kit::A11yCallbacks {
            activation: Box::new(|| None),
            action: Box::new(|_| {}),
            deactivation: Box::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
            }),
        });
        window.unpin_a11y();
        assert_eq!(
            deactivations.load(Ordering::SeqCst),
            0,
            "unpinning nothing is a no-op"
        );

        window.pin_a11y();
        assert!(window.is_a11y_active());
        // An act poll's scope inside the recording: on, then off.
        window.set_a11y(true);
        window.set_a11y(false);
        assert!(
            window.is_a11y_active(),
            "the scope's end is ignored while pinned"
        );
        assert_eq!(deactivations.load(Ordering::SeqCst), 0);

        window.unpin_a11y();
        assert!(!window.is_a11y_active());
        assert_eq!(deactivations.load(Ordering::SeqCst), 1);
        window.set_a11y(true);
        window.set_a11y(false);
        assert!(
            !window.is_a11y_active(),
            "unpinned scopes turn it off again"
        );

        window.pin_a11y();
        window.on_close(Box::new(|| {}));
        assert!(window.close());
        assert!(!window.is_a11y_active());
        assert_eq!(
            deactivations.load(Ordering::SeqCst),
            3,
            "closing a pinned window runs GPUI's deactivation"
        );
        assert!(!window.0.borrow().a11y_pinned, "closing clears the pin");
    }

    #[test]
    fn a_window_reports_whether_it_is_recording() {
        use gpui_pilot_protocol::Recorder;
        let window = solid_window(Rc::new(Cell::new(1)), 8., 9.);
        assert!(!window.is_recording());
        assert!(window.start_recording(Recorder::new(Instant::now(), 60_000, 100)));
        assert!(window.is_recording());
        window.stop_recording();
        assert!(!window.is_recording());
    }

    /// GPU bookkeeping shared with `Measured`.
    #[derive(Default)]
    struct Gpu {
        fragments: Cell<u64>,
        queued: RefCell<Vec<u64>>,
        renders: Cell<u32>,
        takes: Cell<u32>,
        fail_render: Cell<bool>,
        extra: Cell<bool>,
    }

    /// A renderer that measures as gpui-pre-wgpu's does: each `render_scene` queues one entry
    /// of the shared fragment count, a readback queues nothing, and `take_gpu_stats` hands the
    /// queue back with 1 µs of GPU time per fragment.
    struct Measured(Arc<dyn PlatformAtlas>, Rc<Gpu>);

    impl PlatformHeadlessRenderer for Measured {
        fn render_scene_to_image(
            &mut self,
            _: &Scene,
            size: Size<DevicePixels>,
        ) -> Result<RgbaImage> {
            let (w, h) = (size.width.0 as u32, size.height.0 as u32);
            Ok(RgbaImage::from_pixel(w, h, image::Rgba([0, 0, 0, 255])))
        }
        fn render_scene(&mut self, _: &Scene, _: Size<DevicePixels>) -> Result<()> {
            if self.1.fail_render.get() {
                return Err(anyhow!("device lost"));
            }
            self.1.renders.set(self.1.renders.get() + 1);
            self.1.queued.borrow_mut().push(self.1.fragments.get());
            Ok(())
        }
        fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
            self.0.clone()
        }
        fn take_gpu_stats(&mut self) -> Result<gpui_kit::GpuStats> {
            self.1.takes.set(self.1.takes.get() + 1);
            let mut fragments = std::mem::take(&mut *self.1.queued.borrow_mut());
            if self.1.extra.get() {
                fragments.push(1);
            }
            Ok(gpui_kit::GpuStats {
                frame_times: fragments
                    .iter()
                    .map(|f| Duration::from_micros(*f))
                    .collect(),
                vertex_shader_invocations: vec![0; fragments.len()],
                fragment_shader_invocations: fragments,
            })
        }
    }

    fn measured_window() -> (PilotWindow, Rc<Gpu>) {
        let gpu = Rc::new(Gpu::default());
        let handle = WindowHandle::<gpui_kit::ExternalPaths>::new(WindowId::from(1)).into();
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(4.), px(4.)));
        let renderer = Box::new(Measured(Arc::new(NoAtlas), gpu.clone()));
        let window = PilotWindow::new(handle, bounds, 1.0, None, renderer);
        window.set_gpu_measuring(true);
        (window, gpu)
    }

    fn start(window: &PilotWindow) {
        use gpui_pilot_protocol::Recorder;
        assert!(window.start_recording(Recorder::new(Instant::now(), 60_000, 100)));
    }

    fn report_of(window: &PilotWindow) -> gpui_pilot_protocol::FrameReport {
        window
            .stop_recording()
            .expect("recording")
            .finish(Instant::now(), None)
    }

    #[test]
    fn a_recording_pairs_each_lazy_frame_with_its_gpu_cost() {
        let (window, gpu) = measured_window();
        start(&window);
        gpu.fragments.set(100);
        window.draw(&Scene::default());
        gpu.fragments.set(300);
        window.draw(&Scene::default());
        // A frame read back as it is drawn is never measured.
        let watcher = window.ticks();
        window.draw(&Scene::default());
        drop(watcher);
        let report = report_of(&window);
        let measured = report.gpu.clone().expect("gpu");
        let f = &measured.fragments;
        assert_eq!((f.count, f.median, f.max), (2, 100, 300));
        assert_eq!(measured.time.expect("time").count, 2);
        assert_eq!(report.warnings, ["readback_in_work"]);
        assert_eq!(gpu.takes.get(), 2, "start and stop");
    }

    #[test]
    fn a_failed_lazy_render_poisons_gpu_stats_and_renders_with_readback_after() {
        let (window, gpu) = measured_window();
        assert!(!window.gpu_poisoned());
        gpu.fail_render.set(true);
        window.draw(&Scene::default());
        assert_eq!(window.render_error().as_deref(), Some("device lost"));
        assert!(window.gpu_poisoned());
        gpu.fail_render.set(false);
        start(&window);
        window.draw(&Scene::default());
        window.draw(&Scene::default());
        let report = report_of(&window);
        assert_eq!(
            (gpu.renders.get(), window.readbacks()),
            (0, 2),
            "no query is reserved after the failure"
        );
        assert_eq!(report.gpu, None);
        assert_eq!(report.warnings, ["readback_in_work", "gpu_stats_failed"]);
        assert_eq!(gpu.takes.get(), 0, "an orphaned query is never resolved");
    }

    #[test]
    fn drains_every_64_lazy_frames_outside_a_recording_and_only_at_its_ends_inside() {
        let (window, gpu) = measured_window();
        for _ in 0..130 {
            window.draw(&Scene::default());
        }
        assert_eq!(gpu.takes.get(), 2);
        start(&window);
        assert_eq!(gpu.takes.get(), 3);
        for _ in 0..130 {
            window.draw(&Scene::default());
        }
        assert_eq!(gpu.takes.get(), 3);
        let report = report_of(&window);
        assert_eq!(gpu.takes.get(), 4);
        // 130, not 132: the two frames queued before start were drained and dropped.
        assert_eq!(report.gpu.expect("gpu").fragments.count, 130);
    }

    #[test]
    fn a_readback_outside_a_recording_drains() {
        let (window, gpu) = measured_window();
        for _ in 0..3 {
            window.draw(&Scene::default());
        }
        assert!(window.last_frame().unwrap().is_some());
        assert_eq!(gpu.takes.get(), 1);
        assert!(gpu.queued.borrow().is_empty());
    }

    #[test]
    fn a_count_past_4096_layers_of_the_window_poisons_it() {
        let (window, gpu) = measured_window();
        start(&window);
        // The window is 4 by 4 device pixels.
        gpu.fragments.set(16 * 4096 + 1);
        window.draw(&Scene::default());
        let report = report_of(&window);
        assert_eq!(report.gpu, None);
        assert_eq!(report.warnings, ["gpu_stats_failed"]);
        assert!(window.gpu_poisoned());
    }

    #[test]
    fn a_host_without_gpu_stats_warns_off_and_never_drains() {
        let (window, gpu) = measured_window();
        window.set_gpu_measuring(false);
        start(&window);
        window.draw(&Scene::default());
        let report = report_of(&window);
        assert_eq!(report.gpu, None);
        assert_eq!(report.warnings, ["gpu_stats_off"]);
        assert_eq!(gpu.takes.get(), 0);
    }

    #[test]
    fn a_misaligned_drain_drops_gpu_and_says_so() {
        let (window, gpu) = measured_window();
        start(&window);
        gpu.extra.set(true);
        window.draw(&Scene::default());
        let report = report_of(&window);
        assert_eq!(report.gpu, None);
        assert_eq!(report.warnings, ["gpu_stats_misaligned"]);
    }
}

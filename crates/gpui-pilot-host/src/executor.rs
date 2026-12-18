//! `Pilot`: turns one protocol request into snapshot lookups, input dispatched to the main
//! window, and a settle wait, and answers it with a protocol outcome.

use std::{
    cell::RefCell,
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui_kit::{
    AppContext as _, AsyncApp, Bounds, ExternalPaths, FileDropEvent, InputEvent as _, KeyDownEvent,
    KeyUpEvent, Keystroke, Modifiers, Pixels, PlatformInput, Point, PromptLevel, Window, point, px,
};
use gpui_pilot_protocol::{
    Answered, BuildInfo, ComposeEnd, DialogInfo, DialogLevel, ErrorCode, KeyPhase, Modifier,
    MouseButton, Node, Outcome, PickAnswer, PilotError, PromptInfo, PromptKind, Recorder, Rect,
    Reply, Request, Target, WaitUntil, Wheel, WindowInfo, hover_wait_ms, remaining_ms,
};
use image::{ImageFormat, imageops};

use crate::input::{changed_to, drag_press_over, modifier_only, press_keystrokes};
use crate::{
    Actionable, Dialog, Frame, Layering, MAX_NOTCHES, NOTCH_MS_RANGE, Observed, PathPrompt,
    PilotPlatform, PilotWindow, PromptAnswered, Resolved, a11y_only, actionable, authored,
    click_events, describe, dispatch_events, dispatch_keystrokes, drag_move, drag_path,
    drag_release, focused_input_masked, hover_events, live, notch_events, observe, parse_keys,
    resolve, scroll_events, settle, subtree, text_keystrokes, to_nodes,
};

/// How often `tree` re-reads the snapshots while it waits for its target.
const POLL: Duration = Duration::from_millis(16);
/// The largest side, in device pixels, a headless window may be resized to.
const RESIZE_MAX_DEVICE_PX: f32 = 8192.0;
/// How long a screenshot waits for the window's first frame.
const FRAME_WAIT: Duration = Duration::from_secs(2);

/// Executes protocol requests against the app running on one `PilotPlatform`.
pub struct Pilot {
    platform: Rc<PilotPlatform>,
    /// The drag whose button is still down between calls (`Drag { hold }` to `DragOn`).
    held: RefCell<Option<Held>>,
    /// Keys left down by `key` with `hold`, in press order, each a bare key with no modifiers.
    keys_held: RefCell<Vec<Keystroke>>,
    /// The preedit this host set and has not ended: a text-less commit commits it, since a
    /// masked input reads its preedit back as mask characters.
    composing: RefCell<Option<String>>,
}

/// A held drag: its button, the element it started on, where the pointer rests, and the
/// element the last step ended on, which the next step names as its `start`.
#[derive(Clone)]
struct Held {
    button: MouseButton,
    from: Node,
    at: Point<Pixels>,
    last: Node,
}

const HELD: &str = "a button is held; release it with drag";
const KEYS_HELD: &str = "keys are held; release them with key";
const COMPOSITION_OPEN: &str = "a composition is open; end it with compose";
const NOTHING_COMPOSING: &str = "nothing is composing; start one with text";
const NOTHING_FOCUSED: &str = "nothing focused takes text; click an input first";

type Handled<T> = Result<T, PilotError>;

impl Pilot {
    pub fn new(platform: Rc<PilotPlatform>) -> Self {
        Self {
            platform,
            held: RefCell::new(None),
            keys_held: RefCell::new(Vec::new()),
            composing: RefCell::new(None),
        }
    }

    /// The modifiers `key` with `hold` left down, which every key and pointer event carries.
    pub(crate) fn held_modifiers(&self) -> Modifiers {
        modifiers_of(&self.keys_held.borrow())
    }

    /// Handles every request except `Hello` and `Close`, which belong to the socket loop.
    pub async fn handle(&self, request: Request, cx: &mut AsyncApp) -> Outcome {
        match self.run(request, cx).await {
            Ok(reply) => Outcome::Ok(reply),
            Err(error) => Outcome::Err(error),
        }
    }

    async fn run(&self, request: Request, cx: &mut AsyncApp) -> Handled<Reply> {
        if matches!(request, Request::Hello { .. } | Request::Close) {
            return Err(PilotError::new(
                ErrorCode::Internal,
                "hello and close are handled by the socket loop, not the executor",
            ));
        }
        // Anything that moves the pointer or closes the window would tell the app the button
        // is up, so it is refused before any input while a drag is held.
        if self.held.borrow().is_some()
            && matches!(
                request,
                Request::Click { .. }
                    | Request::Hover { .. }
                    | Request::Scroll { .. }
                    | Request::Drop { .. }
                    | Request::Resize { .. }
                    | Request::Type {
                        target: Some(_),
                        ..
                    }
                    | Request::Drag { .. }
                    | Request::CloseWindow { .. }
                    | Request::Compose { .. }
            )
        {
            return Err(PilotError::new(ErrorCode::InvalidArgument, HELD));
        }
        // Typed text and a file drop would arrive with the held keys' modifiers.
        if !self.keys_held.borrow().is_empty()
            && matches!(
                request,
                Request::Type { .. } | Request::Drop { .. } | Request::Compose { .. }
            )
        {
            return Err(PilotError::new(ErrorCode::InvalidArgument, KEYS_HELD));
        }
        let window = self
            .platform
            .main_window()
            .ok_or_else(|| not_running("the app has no open window"))?;
        // A waiting prompt would swallow input in a real window, so refuse it before any
        // target is resolved. `DragOn` and a key release stay out of this list so a held
        // button or key can always be released.
        if matches!(
            request,
            Request::Click { .. }
                | Request::Type { .. }
                | Request::Key {
                    phase: None | Some(KeyPhase::Down),
                    ..
                }
                | Request::Scroll { .. }
                | Request::Hover { .. }
                | Request::Drag { .. }
                | Request::Drop { .. }
                | Request::Compose { .. }
        ) && let Some(dialog) = window.pending_dialog()
        {
            return Err(PilotError::new(
                ErrorCode::Occluded,
                format!(
                    "a dialog is open (\"{}\"); answer it with the dialog tool",
                    dialog.message
                ),
            ));
        }
        // Keys and untargeted text would land inside an open preedit, so they are refused; a
        // pointer press ends it in `act`, once its target is resolved.
        if self.composing.borrow().is_some()
            && matches!(
                request,
                Request::Key { .. } | Request::Type { target: None, .. } | Request::Drop { .. }
            )
        {
            return Err(PilotError::new(
                ErrorCode::InvalidArgument,
                COMPOSITION_OPEN,
            ));
        }
        // A press or a key gives a deactivated window its keyboard focus back; nothing else does.
        if matches!(
            request,
            Request::Click { .. }
                | Request::Drag { .. }
                | Request::Type { .. }
                | Request::Key { .. }
        ) {
            self.reactivate(&window);
        }
        match request {
            Request::Click {
                target,
                button,
                count,
                modifiers,
                timeout_ms,
                settle_ms,
            } => {
                let button = gpui_button(button)?;
                let base = self.held_modifiers();
                let modifiers = gpui_modifiers(&modifiers)? | base;
                let acted = self
                    .act(&window, cx, &target, timeout_ms, true, |window, cx, a| {
                        dispatch_events(
                            window,
                            cx,
                            click_events(a.at, button, count as usize, modifiers, base),
                        );
                    })
                    .await?;
                let settled = self.settle(&window, cx, settle_ms).await;
                Ok(Reply::Click {
                    clicked: acted.node,
                    hit: acted.hit,
                    settled,
                })
            }
            Request::Type {
                text,
                target,
                timeout_ms,
                settle_ms,
            } => {
                // Focus the target with a click in its own update, so the keys below reach
                // whatever the click focused.
                if let Some(target) = target {
                    let left = gpui_kit::MouseButton::Left;
                    self.act(&window, cx, &target, timeout_ms, true, |window, cx, a| {
                        dispatch_events(
                            window,
                            cx,
                            click_events(a.at, left, 1, Default::default(), Default::default()),
                        );
                    })
                    .await?;
                }
                // Read masking before typing: the text may end in a key that moves focus.
                let masked = focus_masked(&window, cx)?;
                let keys = text_keystrokes(&text);
                on_window(&window, cx, |window, cx| {
                    dispatch_keystrokes(window, cx, keys);
                    Ok(())
                })?;
                let settled = self.settle(&window, cx, settle_ms).await;
                Ok(Reply::Type { settled, masked })
            }
            Request::Key {
                keys,
                settle_ms,
                phase: Some(phase),
            } => {
                let keys = parse_keys(&keys)
                    .map_err(|error| PilotError::new(ErrorCode::InvalidKeystroke, error))?;
                let (held, events) = held_events(&self.keys_held.borrow(), keys, phase)?;
                on_window(&window, cx, |window, cx| {
                    dispatch_events(window, cx, events);
                    Ok(())
                })?;
                let names = held.iter().map(held_name).collect();
                *self.keys_held.borrow_mut() = held;
                let settled = self.settle(&window, cx, settle_ms).await;
                Ok(Reply::Key {
                    settled,
                    held: names,
                })
            }
            Request::Key {
                keys,
                settle_ms,
                phase: None,
            } => {
                let keys = parse_keys(&keys)
                    .map_err(|error| PilotError::new(ErrorCode::InvalidKeystroke, error))?;
                let held = self.keys_held.borrow().clone();
                if let Some(key) = keys.iter().find(|k| held.iter().any(|h| h.key == k.key)) {
                    return Err(PilotError::new(
                        ErrorCode::InvalidArgument,
                        format!("`{}` is held; release it with key first", held_name(key)),
                    ));
                }
                let modifiers = self.held_modifiers();
                on_window(&window, cx, |window, cx| {
                    press_keystrokes(window, cx, keys, modifiers);
                    Ok(())
                })?;
                let settled = self.settle(&window, cx, settle_ms).await;
                Ok(Reply::Key {
                    settled,
                    held: held.iter().map(held_name).collect(),
                })
            }
            Request::Scroll {
                target,
                dx,
                dy,
                modifiers,
                wheel,
                timeout_ms,
                settle_ms,
            } => {
                let base = self.held_modifiers();
                let modifiers = gpui_modifiers(&modifiers)? | base;
                if let Some(wheel) = wheel {
                    if wheel.notches_x.unsigned_abs() > MAX_NOTCHES
                        || wheel.notches_y.unsigned_abs() > MAX_NOTCHES
                    {
                        return Err(PilotError::new(
                            ErrorCode::InvalidArgument,
                            format!("at most {MAX_NOTCHES} notches per axis"),
                        ));
                    }
                    if !NOTCH_MS_RANGE.contains(&wheel.notch_ms) {
                        return Err(PilotError::new(
                            ErrorCode::InvalidArgument,
                            "`notch_ms` is between 1 and 1000",
                        ));
                    }
                    self.notches(&window, cx, &target, timeout_ms, wheel, modifiers)
                        .await?;
                    let settled = self.settle(&window, cx, settle_ms).await;
                    return Ok(Reply::Scroll { settled });
                }
                self.act(&window, cx, &target, timeout_ms, false, |window, cx, a| {
                    dispatch_events(window, cx, scroll_events(a.at, dx, dy, modifiers, base));
                })
                .await?;
                let settled = self.settle(&window, cx, settle_ms).await;
                Ok(Reply::Scroll { settled })
            }
            Request::Hover {
                target,
                timeout_ms,
                settle_ms,
            } => {
                let modifiers = self.held_modifiers();
                let acted = self
                    .act(&window, cx, &target, timeout_ms, false, |window, cx, a| {
                        dispatch_events(window, cx, hover_events(a.at, modifiers));
                    })
                    .await?;
                // A tooltip's show timer lies past settle's horizon, so wait it out first,
                // then give settle its whole budget.
                let wait = hover_wait_ms(settle_ms, self.platform.refresh_hz() * 1000);
                if wait > 0 {
                    self.platform
                        .pilot_timers()
                        .timer(Duration::from_millis(wait))
                        .await;
                }
                let settled = self.settle(&window, cx, settle_ms).await;
                Ok(Reply::Hover {
                    hovered: acted.node,
                    hit: acted.hit,
                    settled,
                })
            }
            Request::Drag {
                from,
                to,
                steps,
                button,
                modifiers,
                hold,
                timeout_ms,
                settle_ms,
            } => {
                let base = self.held_modifiers();
                let modifiers = gpui_modifiers(&modifiers)? | base;
                let held_button = button;
                let button = gpui_button(button)?;
                // The drop end is only observed; the source must be enabled, as a click target
                // must, and is pressed once both ends are actionable. Both share one deadline.
                let started = Instant::now();
                let end = self
                    .act(&window, cx, &to, timeout_ms, false, |_, _, _| {})
                    .await?;
                let left_ms = remaining_ms(started, timeout_ms);
                let start = self
                    .act(&window, cx, &from, left_ms, true, |window, cx, a| {
                        dispatch_events(window, cx, drag_press_over(a.at, button, modifiers, base));
                    })
                    .await?;
                // One move per update with a frame between, so GPUI paints the drag and its drop targets.
                for at in drag_path(start.at, end.at, steps.clamp(1, 100)) {
                    self.platform.pilot_timers().timer(POLL).await;
                    on_window(&window, cx, |window, cx| {
                        dispatch_events(window, cx, vec![drag_move(at, button, modifiers)]);
                        Ok(())
                    })?;
                }
                // A held drag skips the release and leaves the button down for `DragOn`.
                if hold {
                    *self.held.borrow_mut() = Some(Held {
                        button: held_button,
                        from: start.node.clone(),
                        at: end.at,
                        last: end.node.clone(),
                    });
                } else {
                    self.platform.pilot_timers().timer(POLL).await;
                    on_window(&window, cx, |window, cx| {
                        dispatch_events(window, cx, drag_release(end.at, button, modifiers, base));
                        Ok(())
                    })?;
                }
                let settled = self.settle(&window, cx, settle_ms).await;
                Ok(Reply::Drag {
                    from: start.node,
                    to: end.node,
                    held: hold,
                    settled,
                    start: None,
                })
            }
            Request::DragOn {
                to,
                steps,
                button,
                hold,
                timeout_ms,
                settle_ms,
            } => {
                let held = self.held.borrow().clone().ok_or_else(|| {
                    PilotError::new(
                        ErrorCode::InvalidArgument,
                        "no button is held; start a drag with from and hold: true",
                    )
                })?;
                if let Some(button) = button
                    && button != held.button
                {
                    return Err(PilotError::new(
                        ErrorCode::InvalidArgument,
                        format!("the held button is {:?}, not {button:?}", held.button),
                    ));
                }
                let pressed = gpui_button(held.button)?;
                // The end is only observed, so a failure here sends nothing and keeps the hold;
                // an omitted `to` names the element under the resting pointer.
                let to = to.unwrap_or(Target::Point {
                    x: held.at.x.into(),
                    y: held.at.y.into(),
                });
                let end = self
                    .act(&window, cx, &to, timeout_ms, false, |_, _, _| {})
                    .await?;
                // Every move carries the button, so GPUI's drag survives; once input is sent a
                // failure releases and drops the hold.
                *self.held.borrow_mut() = None;
                let base = self.held_modifiers();
                let moved = async {
                    for at in drag_path(held.at, end.at, steps.clamp(1, 100)) {
                        self.platform.pilot_timers().timer(POLL).await;
                        on_window(&window, cx, |window, cx| {
                            dispatch_events(window, cx, vec![drag_move(at, pressed, base)]);
                            Ok(())
                        })?;
                    }
                    Ok::<_, PilotError>(())
                }
                .await;
                if let Err(error) = moved {
                    let _ = on_window(&window, cx, |window, cx| {
                        dispatch_events(window, cx, drag_release(end.at, pressed, base, base));
                        Ok(())
                    });
                    return Err(error);
                }
                if hold {
                    *self.held.borrow_mut() = Some(Held {
                        at: end.at,
                        last: end.node.clone(),
                        ..held.clone()
                    });
                } else {
                    self.platform.pilot_timers().timer(POLL).await;
                    on_window(&window, cx, |window, cx| {
                        dispatch_events(window, cx, drag_release(end.at, pressed, base, base));
                        Ok(())
                    })?;
                }
                let settled = self.settle(&window, cx, settle_ms).await;
                Ok(Reply::Drag {
                    from: held.from,
                    to: end.node,
                    held: hold,
                    settled,
                    start: Some(Box::new(held.last)),
                })
            }
            Request::Drop {
                target,
                paths,
                cancel,
                timeout_ms,
                settle_ms,
            } => {
                if paths.is_empty() || paths.iter().any(|path| !path.is_absolute()) {
                    return Err(PilotError::new(
                        ErrorCode::InvalidArgument,
                        "`paths` is a non-empty list of absolute paths",
                    ));
                }
                // The platform's sequence: the paths enter at the target, move there a frame
                // later, then drop or leave a frame after that, so drag-over styles get painted.
                let paths = ExternalPaths(paths.into_iter().collect());
                let acted = self
                    .act(&window, cx, &target, timeout_ms, false, |window, cx, a| {
                        let entered = FileDropEvent::Entered {
                            position: a.at,
                            paths: paths.clone(),
                        };
                        dispatch_events(window, cx, vec![entered.to_platform_input()]);
                    })
                    .await?;
                let at = acted.at;
                let end = if cancel {
                    FileDropEvent::Exited
                } else {
                    FileDropEvent::Submit { position: at }
                };
                for event in [FileDropEvent::Pending { position: at }, end] {
                    self.platform.pilot_timers().timer(POLL).await;
                    on_window(&window, cx, |window, cx| {
                        dispatch_events(window, cx, vec![event.to_platform_input()]);
                        Ok(())
                    })?;
                }
                let settled = self.settle(&window, cx, settle_ms).await;
                Ok(Reply::Drop {
                    over: acted.node,
                    hit: acted.hit,
                    dropped: !cancel,
                    settled,
                })
            }
            Request::Resize {
                width,
                height,
                settle_ms,
            } => {
                gpui_pilot_protocol::check_resize(width, height)
                    .map_err(|message| PilotError::new(ErrorCode::InvalidArgument, message))?;
                // The window renders at device pixels, and a side past the render target limit
                // would break every later frame, so the limit applies after scaling.
                let scale = on_window(&window, cx, |window, _| Ok(window.scale_factor()))?;
                if width * scale > RESIZE_MAX_DEVICE_PX || height * scale > RESIZE_MAX_DEVICE_PX {
                    return Err(PilotError::new(
                        ErrorCode::InvalidArgument,
                        format!(
                            "a {width}x{height} window at scale {scale} exceeds \
                             {RESIZE_MAX_DEVICE_PX} device pixels per side"
                        ),
                    ));
                }
                // No pointer event is sent: the pointer stays where GPUI last saw it, so hover
                // and tooltips are re-decided at the same point in the new layout.
                let pointer = on_window(&window, cx, |window, _| Ok(window.mouse_position()))?;
                let size = gpui_kit::size(gpui_kit::px(width), gpui_kit::px(height));
                window.resize_to(size, pointer);
                let settled = self.settle(&window, cx, settle_ms).await;
                let info = on_window(&window, cx, |window, _| {
                    let size = window.viewport_size();
                    Ok(WindowInfo::new(
                        size.width.into(),
                        size.height.into(),
                        window.scale_factor(),
                    ))
                })?;
                Ok(Reply::Resize {
                    window: info,
                    settled,
                })
            }
            Request::Dialog {
                button,
                timeout_ms,
                settle_ms,
            } => {
                self.dialog(&window, cx, button, timeout_ms, settle_ms)
                    .await
            }
            Request::Wait { until, timeout_ms } => self.wait(&window, cx, until, timeout_ms).await,
            Request::PickFile {
                answer, settle_ms, ..
            } => {
                let (answered, prompt) = match answer {
                    PickAnswer::Paths(paths) => self.platform.answer_prompt(Some(paths)),
                    PickAnswer::Cancel => self.platform.answer_prompt(None),
                    PickAnswer::Fail(message) => self.platform.fail_prompt(message),
                    other => return Err(unsupported(format!("pick answer {other:?}"))),
                };
                let settled = self.settle(&window, cx, settle_ms).await;
                Ok(Reply::PickFile {
                    answered: answered_of(answered),
                    prompt: prompt.map(prompt_info),
                    settled,
                })
            }
            Request::Clipboard { set, settle_ms } => {
                if let Some(text) = set {
                    self.platform.set_clipboard_text(text);
                }
                let settled = self.settle(&window, cx, settle_ms).await;
                let text = self.platform.clipboard_text();
                Ok(Reply::Clipboard { text, settled })
            }
            Request::Tree {
                within,
                wait_for,
                timeout_ms,
                settle_ms,
            } => {
                self.tree(&window, cx, within, wait_for, timeout_ms, settle_ms)
                    .await
            }
            Request::Screenshot { target, path } => {
                self.screenshot(&window, cx, target, &path).await
            }
            // The app's should-close handler decides, as on a compositor's close request. An
            // agreeing window stays open until the reply is out; `finish_window_close` ends it.
            Request::CloseWindow { settle_ms, .. } => {
                if window.should_close() {
                    return Ok(Reply::CloseWindow {
                        closed: true,
                        settled: true,
                    });
                }
                let settled = self.settle(&window, cx, settle_ms).await;
                Ok(Reply::CloseWindow {
                    closed: false,
                    settled,
                })
            }
            // Pin before the refresh so the priming frame builds the tree, and create the
            // recorder after it so that frame is not stamped. A gone window drops the pin.
            Request::FramesStart { idle_ms, a11y } => {
                if window.is_recording() {
                    return Err(PilotError::new(
                        ErrorCode::InvalidArgument,
                        "frames is already recording; call frames stop first",
                    ));
                }
                if a11y {
                    window.pin_a11y();
                    let refreshed = on_window(&window, cx, |window, _| {
                        window.refresh();
                        Ok(())
                    });
                    if let Err(error) = refreshed {
                        window.unpin_a11y();
                        return Err(error);
                    }
                    window.tick();
                }
                let refresh_mhz = self.platform.refresh_hz() * 1000;
                let recorder = Recorder::new(Instant::now(), refresh_mhz, idle_ms).with_a11y(a11y);
                if !window.start_recording(recorder) {
                    return Err(PilotError::new(
                        ErrorCode::InvalidArgument,
                        "frames is already recording; call frames stop first",
                    ));
                }
                Ok(Reply::FramesStarted { refresh_mhz })
            }
            Request::FramesStop => {
                window.unpin_a11y();
                let recorder = window.stop_recording().ok_or_else(|| {
                    PilotError::new(
                        ErrorCode::InvalidArgument,
                        "frames is not recording; call frames start first",
                    )
                })?;
                let build =
                    BuildInfo::new(env!("GPUI_PILOT_HOST_OPT_LEVEL"), cfg!(debug_assertions));
                Ok(Reply::Frames(recorder.finish(Instant::now(), Some(build))))
            }
            Request::Compose {
                text,
                end,
                target,
                timeout_ms,
                settle_ms,
            } => {
                check_compose_arguments(text.as_deref(), end, target.as_ref())?;
                // A commit or cancel needs something to end: refuse it by host state before
                // any input. Deactivate is focus loss, which Wayland sends with or without one.
                let idle = self.composing.borrow().is_none();
                if idle && text.is_none() && end.is_some() && end != Some(ComposeEnd::Deactivate) {
                    return Err(PilotError::new(
                        ErrorCode::InvalidArgument,
                        NOTHING_COMPOSING,
                    ));
                }
                let (masked, marked) = self
                    .compose(&window, cx, text, end, target.as_ref(), timeout_ms)
                    .await?;
                let settled = self.settle(&window, cx, settle_ms).await;
                let active = on_window(&window, cx, |window, _| Ok(window.is_window_active()))?;
                let composing = self.composing.borrow().is_some();
                let marked = marked.filter(|_| !masked);
                Ok(Reply::Compose {
                    composing,
                    marked,
                    masked,
                    active,
                    settled,
                })
            }
            other => Err(unsupported(format!("request {other:?}"))),
        }
    }

    /// Gives the window keyboard focus back if `deactivate` took it, as the compositor does
    /// when the user returns to the window.
    fn reactivate(&self, window: &PilotWindow) {
        if !window.active() {
            window.set_active(true);
        }
    }

    /// Ends the composition for a pointer press, as the Wayland client unmarks before one:
    /// the preedit stays as text and the host forgets it.
    fn end_for_press(&self, window: &PilotWindow) {
        self.composing.borrow_mut().take();
        window.with_input_handler(|handler| handler.unmark_text());
    }

    /// Runs one `compose` step through the focused input's handler, outside any update, and
    /// checks what the input reads back; returns whether the focused input is masked and
    /// the preedit it reads back.
    async fn compose(
        &self,
        window: &PilotWindow,
        cx: &mut AsyncApp,
        text: Option<String>,
        end: Option<ComposeEnd>,
        target: Option<&Target>,
        timeout_ms: u64,
    ) -> Handled<(bool, Option<String>)> {
        // With nothing composing, deactivate is the Wayland Leave alone: no input handler is
        // needed, and an already inactive window gets no second focus loss.
        if text.is_none()
            && end == Some(ComposeEnd::Deactivate)
            && self.composing.borrow().is_none()
        {
            if window.active() {
                self.deactivate(window, cx)?;
            }
            return Ok((false, None));
        }
        self.reactivate(window);
        if let Some(target) = target {
            let left = gpui_kit::MouseButton::Left;
            self.act(window, cx, target, timeout_ms, true, |window, cx, a| {
                dispatch_events(
                    window,
                    cx,
                    click_events(a.at, left, 1, Default::default(), Default::default()),
                );
            })
            .await?;
        }
        // A tick makes GPUI install the focused element's handler.
        window.tick();
        if window.with_input_handler(|_| ()).is_none() {
            return Err(PilotError::new(ErrorCode::InvalidArgument, NOTHING_FOCUSED));
        }
        let masked = focus_masked(window, cx)?;
        let handler = |f: &mut dyn FnMut(&mut gpui_kit::PlatformInputHandler)| {
            window
                .with_input_handler(f)
                .ok_or_else(|| PilotError::new(ErrorCode::InvalidArgument, NOTHING_FOCUSED))
        };
        let preedit = match end {
            None => {
                let text = text.unwrap_or_default();
                handler(&mut |h| h.replace_and_mark_text_in_range(None, &text, None))?;
                Some(text)
            }
            Some(ComposeEnd::Commit) => {
                let Some(commit) = text.or_else(|| self.composing.borrow().clone()) else {
                    return Err(PilotError::new(
                        ErrorCode::InvalidArgument,
                        NOTHING_COMPOSING,
                    ));
                };
                // The Wayland client sends a one-byte commit as a key press, longer ones
                // through the handler.
                if commit.len() == 1 {
                    let keystroke = Keystroke {
                        modifiers: Modifiers::default(),
                        key: commit.clone(),
                        key_char: Some(commit),
                    };
                    on_window(window, cx, |window, cx| {
                        window.dispatch_keystroke(keystroke, cx);
                        Ok(())
                    })?;
                } else {
                    handler(&mut |h| h.replace_text_in_range(None, &commit))?;
                }
                None
            }
            Some(ComposeEnd::Cancel | ComposeEnd::Deactivate) => {
                handler(&mut |h| {
                    if let Some(range) = h.marked_text_range() {
                        h.replace_text_in_range(Some(range), "");
                    }
                })?;
                None
            }
            Some(other) => return Err(unsupported(format!("compose end {other:?}"))),
        };
        let read = window.with_input_handler(|h| {
            let range = h.marked_text_range();
            let text = range
                .clone()
                .and_then(|range| h.text_for_range(range, &mut None));
            (range, text)
        });
        let (marked, read) = read.unwrap_or_default();
        match (&preedit, marked) {
            (Some(_), None) => {
                *self.composing.borrow_mut() = None;
                return Err(PilotError::new(
                    ErrorCode::Internal,
                    "the preedit was set but no marked range was read back",
                ));
            }
            (None, Some(range)) => {
                return Err(PilotError::new(
                    ErrorCode::Internal,
                    format!("the {} left a marked range {range:?}", end_word(end)),
                ));
            }
            _ => {}
        }
        *self.composing.borrow_mut() = preedit;
        if end == Some(ComposeEnd::Deactivate) {
            self.deactivate(window, cx)?;
        }
        Ok((masked, read))
    }

    /// Takes keyboard focus from the window, failing closed if GPUI did not take the change
    /// (its active-status callback swallows an update that fails while the window is moved out).
    fn deactivate(&self, window: &PilotWindow, cx: &mut AsyncApp) -> Handled<()> {
        window.set_active(false);
        if on_window(window, cx, |window, _| Ok(window.is_window_active()))? {
            return Err(PilotError::new(
                ErrorCode::Internal,
                "deactivate left the window active",
            ));
        }
        Ok(())
    }

    /// Runs GPUI's close path for the main window (its `on_close` callback), which removes it.
    /// Call it after a `CloseWindow` reply with `closed: true` has been written.
    pub fn finish_window_close(&self, _cx: &mut AsyncApp) {
        if let Some(window) = self.platform.main_window() {
            window.close();
        }
    }

    /// Reaches `target`, then sends one wheel event per notch on absolute deadlines on the
    /// pilot's own timers, so settle never counts them as app work and a late notch never
    /// delays the next; the modifiers return to `base` after the last notch.
    async fn notches(
        &self,
        window: &PilotWindow,
        cx: &mut AsyncApp,
        target: &Target,
        timeout_ms: u64,
        wheel: Wheel,
        modifiers: gpui_kit::Modifiers,
    ) -> Handled<()> {
        let base = self.held_modifiers();
        let acted = self
            .act(window, cx, target, timeout_ms, false, |window, cx, a| {
                let press =
                    notch_events(a.at, wheel.notches_x, wheel.notches_y, modifiers, base).press;
                dispatch_events(window, cx, press);
            })
            .await?;
        let events = notch_events(acted.at, wheel.notches_x, wheel.notches_y, modifiers, base);
        let period = Duration::from_millis(wheel.notch_ms);
        let first = Instant::now();
        // The ticker holds a frame while a notch is overdue; the guard clears that on any exit.
        let _due = NotchDue(window);
        for (i, notch) in events.notches.into_iter().enumerate() {
            let scheduled = first + period * i as u32;
            window.set_notch_due(Some(scheduled));
            let now = Instant::now();
            // A notch already overdue goes out at once, so a backlog may coalesce into one draw.
            if scheduled > now {
                self.platform.pilot_timers().timer(scheduled - now).await;
            }
            window.record_notch(scheduled, Instant::now());
            on_window(window, cx, |window, cx| {
                dispatch_events(window, cx, vec![notch]);
                Ok(())
            })?;
        }
        on_window(window, cx, |window, cx| {
            dispatch_events(window, cx, events.release);
            Ok(())
        })
    }

    /// Polls every 16 ms until `actionable` holds for the same bounds twice in a row, then
    /// runs `dispatch` in that same update and returns the actionable target. A point target
    /// or `timeout_ms == 0` acts on the first success; at the deadline an unstable success
    /// is acted on, and a retryable failure returns with `after N ms: ` before its message.
    /// A press (`need_enabled`) ends an open composition just before its input, never earlier.
    async fn act(
        &self,
        window: &PilotWindow,
        cx: &mut AsyncApp,
        target: &Target,
        timeout_ms: u64,
        need_enabled: bool,
        dispatch: impl Fn(&mut Window, &mut gpui_kit::App, &Actionable),
    ) -> Handled<Actionable> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let once = timeout_ms == 0 || matches!(target, Target::Point { .. });
        let mut stable_since: Option<Rect> = None;
        loop {
            let expired = Instant::now() >= deadline;
            // The unmark must run outside any update, so a press while composing leaves the
            // forced frame's update undispatched and sends its input in the next one, no tick between.
            let unmark = need_enabled && self.composing.borrow().is_some();
            // Rank, turn accessibility off and dispatch in the forced frame's update, so the
            // tree matches the snapshots and the input's frame runs inactive.
            let (result, acted) = observe_with_a11y(window, cx, |observed, window, cx| {
                let result = actionable(&observed, target, need_enabled);
                let ready = result.as_ref().is_ok_and(|a| {
                    once || expired || stable_since.as_ref() == Some(&a.node.bounds)
                });
                if let (true, false, Ok(a)) = (ready, unmark, &result) {
                    dispatch(window, cx, a);
                }
                Ok((result, ready))
            })?;
            match result {
                Ok(a) if acted && unmark => {
                    self.end_for_press(window);
                    on_window(window, cx, |window, cx| {
                        dispatch(window, cx, &a);
                        Ok(())
                    })?;
                    return Ok(a);
                }
                Ok(a) if acted => return Ok(a),
                Ok(a) => stable_since = Some(a.node.bounds),
                Err(error) if !retryable(error.code) || once => return Err(error),
                Err(mut error) if expired => {
                    error.message = format!("after {timeout_ms} ms: {}", error.message);
                    return Err(error);
                }
                Err(_) => stable_since = None,
            }
            self.platform.pilot_timers().timer(POLL).await;
        }
    }

    async fn settle(&self, window: &PilotWindow, cx: &AsyncApp, settle_ms: u64) -> bool {
        let budget = Duration::from_millis(settle_ms);
        settle(&self.platform, window, cx, budget).await.settled
    }

    /// Settles for up to `settle_ms`, polls the snapshots until `wait_for` resolves, then
    /// lists every node, or only those under `within`'s path. A target that is ambiguous or
    /// unsupported fails at once.
    async fn tree(
        &self,
        window: &PilotWindow,
        cx: &mut AsyncApp,
        within: Option<Target>,
        wait_for: Option<Target>,
        timeout_ms: u64,
        settle_ms: u64,
    ) -> Handled<Reply> {
        if let Some(Target::Point { .. }) = within {
            return Err(unsupported("`within` takes an element target, not a point"));
        }
        // The reply reports this settle, so the agent can tell a quiet tree from a cut-off one.
        let settled = settle(&self.platform, window, cx, Duration::from_millis(settle_ms)).await;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let observed = loop {
            let observed = observe_with_a11y(window, cx, |observed, _, _| Ok(observed))?;
            let Some(wanted) = &wait_for else {
                break observed;
            };
            match resolve(&observed, wanted) {
                Ok(_) => break observed,
                Err(error) if error.code != ErrorCode::ElementNotFound => return Err(error),
                Err(error) if Instant::now() >= deadline => {
                    let mut timeout = PilotError::new(
                        ErrorCode::Timeout,
                        format!("after {timeout_ms} ms: {}", error.message),
                    );
                    timeout.nearest = error.nearest;
                    return Err(timeout);
                }
                Err(_) => self.platform.pilot_timers().timer(POLL).await,
            }
        };
        let nodes = match &within {
            Some(within) => subtree(&observed, within)?,
            None => to_nodes(&observed),
        };
        Ok(Reply::Tree {
            nodes,
            prompt: self.platform.pending_prompt().map(prompt_info),
            pick_queued: self.platform.has_queued_answer(),
            dialog: window.pending_dialog().map(dialog_info),
            settled: Some(settled.settled),
            settle_elapsed_ms: Some(u64::try_from(settled.elapsed.as_millis()).unwrap_or(u64::MAX)),
        })
    }

    /// Without a button, settles and reports the pending dialog. With one, waits up to
    /// `timeout_ms` for a dialog, answers it by exact label, settles and reports what was answered.
    async fn dialog(
        &self,
        window: &PilotWindow,
        cx: &mut AsyncApp,
        button: Option<String>,
        timeout_ms: u64,
        settle_ms: u64,
    ) -> Handled<Reply> {
        let Some(label) = button else {
            let settled = self.settle(window, cx, settle_ms).await;
            return Ok(Reply::Dialog {
                dialog: window.pending_dialog().map(dialog_info),
                answered: None,
                settled,
            });
        };
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let dialog = loop {
            if let Some(dialog) = window.pending_dialog() {
                break dialog;
            }
            if Instant::now() >= deadline {
                return Err(PilotError::new(
                    ErrorCode::Timeout,
                    format!("after {timeout_ms} ms: no dialog is open"),
                ));
            }
            self.platform.pilot_timers().timer(POLL).await;
        };
        let Some(index) = dialog.buttons.iter().position(|b| *b == label) else {
            return Err(PilotError::new(
                ErrorCode::ElementNotFound,
                format!(
                    "the dialog has no button \"{label}\"; its buttons are {:?}",
                    dialog.buttons
                ),
            ));
        };
        if !window.answer_dialog(index) {
            return Err(PilotError::new(
                ErrorCode::ElementNotFound,
                "the dialog was answered or replaced before the button was pressed",
            ));
        }
        let settled = self.settle(window, cx, settle_ms).await;
        Ok(Reply::Dialog {
            dialog: Some(dialog_info(dialog)),
            answered: Some(label),
            settled,
        })
    }

    /// Sleeps for `Elapsed`, or polls the snapshots until a `Visible` target has a visible
    /// match or a `Gone` target has none. Running out of time is `Timeout`; a point target,
    /// and any failure the app's loading cannot clear, fail at once.
    async fn wait(
        &self,
        window: &PilotWindow,
        cx: &mut AsyncApp,
        until: WaitUntil,
        timeout_ms: u64,
    ) -> Handled<Reply> {
        let started = Instant::now();
        let waited_ms = || started.elapsed().as_millis() as u64;
        let (target, gone) = match until {
            WaitUntil::Elapsed(ms) => {
                let pause = Duration::from_millis(ms);
                self.platform.pilot_timers().timer(pause).await;
                return Ok(Reply::Wait {
                    node: None,
                    waited_ms: waited_ms(),
                });
            }
            WaitUntil::Visible(target) => (target, false),
            WaitUntil::Gone(target) => (target, true),
            other => return Err(unsupported(format!("wait until {other:?}"))),
        };
        if let Target::Point { .. } = target {
            return Err(unsupported("`wait` takes an element target, not a point"));
        }
        let deadline = started + Duration::from_millis(timeout_ms);
        loop {
            let observed = observe_with_a11y(window, cx, |observed, _, _| Ok(observed))?;
            let resolved = resolve(&observed, &target);
            let poll = if gone {
                gone_poll(resolved)
            } else {
                visible_poll(resolved)
            };
            match poll {
                Poll::Done(node) => {
                    return Ok(Reply::Wait {
                        node,
                        waited_ms: waited_ms(),
                    });
                }
                Poll::Failed(error) => return Err(error),
                Poll::Pending(mut timeout) if Instant::now() >= deadline => {
                    timeout.message = format!("after {timeout_ms} ms: {}", timeout.message);
                    return Err(timeout);
                }
                Poll::Pending(_) => self.platform.pilot_timers().timer(POLL).await,
            }
        }
    }

    /// The latest presented frame, waiting up to `FRAME_WAIT` for the first one.
    async fn presented_frame(&self, window: &PilotWindow) -> Handled<Frame> {
        let started = Instant::now();
        loop {
            if let Some(frame) = latest_frame(window)? {
                return Ok(frame);
            }
            if started.elapsed() >= FRAME_WAIT {
                let message = "the window presented no frame within 2 s";
                return Err(PilotError::new(ErrorCode::Timeout, message));
            }
            self.platform.pilot_timers().timer(POLL).await;
        }
    }

    /// Writes the latest frame, cropped to the target's bounds when one is given, as a PNG.
    async fn screenshot(
        &self,
        window: &PilotWindow,
        cx: &mut AsyncApp,
        target: Option<Target>,
        path: &Path,
    ) -> Handled<Reply> {
        // An element target is looked up as `act` sees it, a11y-only rows included, and the
        // frame is taken after that look so its pixels match the bounds.
        let (frame, scale, area) = match &target {
            None => {
                let frame = self.presented_frame(window).await?;
                let scale = on_window(window, cx, |window, _| Ok(window.scale_factor()))?;
                (frame, scale, None)
            }
            Some(Target::Point { .. }) => {
                return Err(unsupported("a screenshot target must be an element"));
            }
            Some(target) => {
                let (observed, scale) = observe_with_a11y(window, cx, |observed, window, _| {
                    Ok((observed, window.scale_factor()))
                })?;
                let area = element(resolve(&observed, target)?)?.bounds;
                (self.presented_frame(window).await?, scale, Some(area))
            }
        };
        let image = &*frame.image;
        let shot = match area {
            None => image.clone(),
            // Device pixels are logical bounds times the scale, clamped to the frame.
            Some(area) => {
                let device = |logical: f32, limit: u32| {
                    ((logical * scale).round().max(0.0) as u32).min(limit)
                };
                let (x0, y0) = (
                    device(area.x, image.width()),
                    device(area.y, image.height()),
                );
                let x1 = device(area.x + area.w, image.width());
                let y1 = device(area.y + area.h, image.height());
                imageops::crop_imm(image, x0, y0, x1 - x0, y1 - y0).to_image()
            }
        };
        shot.save_with_format(path, ImageFormat::Png)
            .map_err(|error| internal(format!("writing {}: {error}", path.display())))?;
        Ok(Reply::Screenshot {
            w: shot.width(),
            h: shot.height(),
            scale,
        })
    }
}

/// Refuses a `compose` whose arguments cannot describe one input-method step: a preedit or
/// commit needs non-empty text, cancel and deactivate take none, and `target` focuses only
/// for text, since its click would end the composition an end without text acts on.
fn check_compose_arguments(
    text: Option<&str>,
    end: Option<ComposeEnd>,
    target: Option<&Target>,
) -> Handled<()> {
    let refuse = |message: &str| Err(PilotError::new(ErrorCode::InvalidArgument, message));
    if text.is_none() && end.is_none() {
        return refuse("compose needs text, end, or both");
    }
    if text == Some("") {
        return refuse("compose text must not be empty; use end cancel to clear a preedit");
    }
    if text.is_some() && matches!(end, Some(ComposeEnd::Cancel | ComposeEnd::Deactivate)) {
        return refuse("text goes only with a preedit or a commit, not with cancel or deactivate");
    }
    if target.is_some() && text.is_none() {
        return refuse("target goes only with text: its click would end the composition");
    }
    Ok(())
}

/// The word the `compose` tool uses for an end, for messages.
fn end_word(end: Option<ComposeEnd>) -> &'static str {
    match end {
        None => "preedit",
        Some(ComposeEnd::Commit) => "commit",
        Some(ComposeEnd::Cancel) => "cancel",
        Some(ComposeEnd::Deactivate) => "deactivate",
        Some(_) => "end",
    }
}

/// The modifiers among `held` keys.
fn modifiers_of(held: &[Keystroke]) -> Modifiers {
    held.iter()
        .filter_map(modifier_only)
        .fold(Modifiers::default(), |all, one| all | one)
}

/// A held key's name in replies: `ctrl` and `super` for GPUI's `control` and `platform`.
fn held_name(key: &Keystroke) -> String {
    match key.key.as_str() {
        "control" => "ctrl".into(),
        "platform" => "super".into(),
        other => other.into(),
    }
}

/// Validates a hold or release of `keys` against the `held` set and returns the set after it
/// with the events that get there; nothing is sent when any key is refused. A held key goes
/// down once and never repeats; a release reports the modifiers still held.
fn held_events(
    held: &[Keystroke],
    keys: Vec<Keystroke>,
    phase: KeyPhase,
) -> Handled<(Vec<Keystroke>, Vec<PlatformInput>)> {
    let mut next = held.to_vec();
    let mut events = Vec::new();
    for key in keys {
        if key.modifiers != Modifiers::default() || key.key == "function" {
            return Err(PilotError::new(
                ErrorCode::InvalidKeystroke,
                format!(
                    "{:?}: hold a lone shift, ctrl, alt or super, or a key without modifiers",
                    key.unparse(gpui_kit::OperatingSystem::Linux)
                ),
            ));
        }
        let name = held_name(&key);
        let is_modifier = modifier_only(&key).is_some();
        match phase {
            KeyPhase::Down => {
                if next.iter().any(|h| h.key == key.key) {
                    return Err(PilotError::new(
                        ErrorCode::InvalidArgument,
                        format!("`{name}` is already held"),
                    ));
                }
                // GPUI's Wayland key repeat tracks one keycode, so one non-modifier at a time.
                if !is_modifier && next.iter().any(|h| modifier_only(h).is_none()) {
                    return Err(PilotError::new(
                        ErrorCode::InvalidArgument,
                        format!("`{name}`: only one key besides modifiers can be held"),
                    ));
                }
                next.push(key.clone());
                let modifiers = modifiers_of(&next);
                events.push(if is_modifier {
                    changed_to(modifiers)
                } else {
                    PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: Keystroke { modifiers, ..key },
                        is_held: false,
                        prefer_character_input: false,
                    })
                });
            }
            KeyPhase::Up => {
                let Some(at) = next.iter().position(|h| h.key == key.key) else {
                    return Err(PilotError::new(
                        ErrorCode::InvalidArgument,
                        format!("`{name}` is not held"),
                    ));
                };
                next.remove(at);
                let modifiers = modifiers_of(&next);
                events.push(if is_modifier {
                    changed_to(modifiers)
                } else {
                    PlatformInput::KeyUp(KeyUpEvent {
                        keystroke: Keystroke { modifiers, ..key },
                    })
                });
            }
            _ => {
                return Err(PilotError::new(
                    ErrorCode::InvalidArgument,
                    "unknown key phase",
                ));
            }
        }
    }
    Ok((next, events))
}

/// Clears the window's due notch when a notch run ends, early returns included.
struct NotchDue<'a>(&'a PilotWindow);

impl Drop for NotchDue<'_> {
    fn drop(&mut self) {
        self.0.set_notch_due(None);
    }
}

/// Runs `f` on the window inside one app update; a closed window or a quitting app is
/// `NotRunning`. `update_window` leaves the root view unleased, so dispatch can redraw it.
fn on_window<T>(
    window: &PilotWindow,
    cx: &mut AsyncApp,
    f: impl FnOnce(&mut Window, &mut gpui_kit::App) -> Handled<T>,
) -> Handled<T> {
    cx.update_window(window.handle(), |_, window, cx| f(window, cx))
        .map_err(|error| not_running(format!("the window is gone: {error}")))?
}

/// Ticks inactive, draws one frame with accessibility on, then in one update observes the
/// snapshots, ranks and describes them, appends `a11y_only`, `authored` and `live` rows (each
/// read against the snapshots alone), turns accessibility off (unless a recording pinned it) and
/// runs `f`.
/// Without a tree the snapshots pass through unranked.
fn observe_with_a11y<R>(
    window: &PilotWindow,
    cx: &mut AsyncApp,
    f: impl FnOnce(Vec<Observed>, &mut Window, &mut gpui_kit::App) -> Handled<R>,
) -> Handled<R> {
    // Draw pending changes inactive first, so a menu an unsettled input opened never opens on
    // the forced frame. The refresh makes that frame re-render cached views, so they add nodes.
    window.tick();
    let a11y = A11yScope::activate(window);
    on_window(window, cx, |window, _| {
        window.refresh();
        Ok(())
    })?;
    window.tick();
    on_window(window, cx, |gpui_window, cx| {
        let mut observed = observe(gpui_window);
        if let Some(tree) = window.a11y_tree() {
            let layering = Layering::from_update(&tree);
            layering.assign(&mut observed);
            describe(&tree, &mut observed);
            let scale = gpui_window.scale_factor();
            // Row centres are relative to the content, so visibility is judged against the
            // window's own area, never its place on the screen.
            let area = Bounds::new(point(px(0.), px(0.)), gpui_window.viewport_size());
            let rows = a11y_only(&tree, &layering, &observed, scale, area);
            let shapes = authored(&tree, &layering, &observed, scale, area);
            let regions = live(&tree, &layering, &observed, scale, area);
            observed.extend(rows);
            observed.extend(shapes);
            observed.extend(regions);
        }
        a11y.end();
        f(observed, gpui_window, cx)
    })
}

/// One look at a `wait` target: finished, still waiting (with the error a timeout reports
/// now), or failed for good.
enum Poll {
    Done(Option<Node>),
    Pending(PilotError),
    Failed(PilotError),
}

/// A visible single match ends the wait; a missing or hidden one keeps it going.
fn visible_poll(resolved: Result<Resolved, PilotError>) -> Poll {
    match resolved {
        Ok(Resolved::Element(node)) if node.visible => Poll::Done(Some(node)),
        Ok(Resolved::Element(node)) => {
            let mut timeout = PilotError::new(ErrorCode::Timeout, "the only match is hidden");
            timeout.nearest = vec![node.path];
            Poll::Pending(timeout)
        }
        Err(error) if error.code == ErrorCode::ElementNotFound => {
            let mut timeout = PilotError::new(ErrorCode::Timeout, error.message);
            timeout.nearest = error.nearest;
            Poll::Pending(timeout)
        }
        Err(error) => Poll::Failed(error),
        Ok(Resolved::Point(_)) => Poll::Failed(unsupported("this target must be an element")),
    }
}

/// No visible match ends the wait: none at all, a hidden one, or several that are all
/// hidden. Visible matches keep it going and are listed if it times out.
fn gone_poll(resolved: Result<Resolved, PilotError>) -> Poll {
    let visible = match resolved {
        Err(error) if error.code == ErrorCode::ElementNotFound => Vec::new(),
        Err(error) if error.code == ErrorCode::Ambiguous => {
            error.matches.into_iter().filter(|n| n.visible).collect()
        }
        Err(error) => return Poll::Failed(error),
        Ok(Resolved::Element(node)) => Some(node).filter(|n| n.visible).into_iter().collect(),
        Ok(Resolved::Point(_)) => {
            return Poll::Failed(unsupported("this target must be an element"));
        }
    };
    if visible.is_empty() {
        return Poll::Done(None);
    }
    let message = format!("{} visible element(s) still match", visible.len());
    let mut timeout = PilotError::new(ErrorCode::Timeout, message);
    timeout.matches = visible;
    Poll::Pending(timeout)
}

/// Whether the focused input hides its text, from the snapshots of a frame drawn after the
/// focusing click.
fn focus_masked(window: &PilotWindow, cx: &mut AsyncApp) -> Handled<bool> {
    window.tick();
    on_window(window, cx, |window, _| Ok(focused_input_masked(window)))
}

/// Accessibility turned on for one `act` poll; `end` or a drop on any exit turns it off.
struct A11yScope<'a> {
    window: &'a PilotWindow,
    active: std::cell::Cell<bool>,
}

impl<'a> A11yScope<'a> {
    fn activate(window: &'a PilotWindow) -> Self {
        window.set_a11y(true);
        Self {
            window,
            active: std::cell::Cell::new(true),
        }
    }

    fn end(&self) {
        if self.active.replace(false) {
            self.window.set_a11y(false);
        }
    }
}

impl Drop for A11yScope<'_> {
    fn drop(&mut self) {
        self.end();
    }
}

/// Conditions that may clear while the app keeps loading or animating.
fn retryable(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::ElementNotFound | ErrorCode::Occluded | ErrorCode::Disabled
    )
}

fn element(resolved: Resolved) -> Handled<Node> {
    match resolved {
        Resolved::Element(node) => Ok(node),
        _ => Err(unsupported("this target must be an element")),
    }
}

fn gpui_button(button: MouseButton) -> Handled<gpui_kit::MouseButton> {
    match button {
        MouseButton::Left => Ok(gpui_kit::MouseButton::Left),
        MouseButton::Right => Ok(gpui_kit::MouseButton::Right),
        MouseButton::Middle => Ok(gpui_kit::MouseButton::Middle),
        other => Err(unsupported(format!("mouse button {other:?}"))),
    }
}

fn gpui_modifiers(modifiers: &[Modifier]) -> Handled<gpui_kit::Modifiers> {
    let mut held = gpui_kit::Modifiers::default();
    for modifier in modifiers {
        match modifier {
            Modifier::Ctrl => held.control = true,
            Modifier::Alt => held.alt = true,
            Modifier::Shift => held.shift = true,
            Modifier::Super => held.platform = true,
            other => return Err(unsupported(format!("modifier {other:?}"))),
        }
    }
    Ok(held)
}

fn answered_of(answered: PromptAnswered) -> Answered {
    match answered {
        PromptAnswered::Open => Answered::Open,
        PromptAnswered::Save => Answered::Save,
        PromptAnswered::Queued => Answered::Queued,
        PromptAnswered::Cancelled => Answered::Cancelled,
        PromptAnswered::Failed => Answered::Failed,
    }
}

fn prompt_info(prompt: PathPrompt) -> PromptInfo {
    match prompt {
        PathPrompt::Open { multiple, .. } => PromptInfo::new(PromptKind::Open, multiple),
        PathPrompt::Save {
            directory,
            suggested_name,
        } => {
            let mut info = PromptInfo::new(PromptKind::Save, false);
            info.directory = Some(directory);
            info.suggested_name = suggested_name;
            info
        }
    }
}

fn dialog_info(dialog: Dialog) -> DialogInfo {
    let level = match dialog.level {
        PromptLevel::Info => DialogLevel::Info,
        PromptLevel::Warning => DialogLevel::Warning,
        PromptLevel::Critical => DialogLevel::Critical,
    };
    let mut info = DialogInfo::new(level, dialog.message, dialog.buttons);
    info.detail = dialog.detail;
    info
}

fn not_running(message: impl Into<String>) -> PilotError {
    PilotError::new(ErrorCode::NotRunning, message)
}

fn unsupported(message: impl Into<String>) -> PilotError {
    PilotError::new(ErrorCode::Unsupported, message)
}

fn internal(message: impl Into<String>) -> PilotError {
    PilotError::new(ErrorCode::Internal, message)
}

/// The window's latest frame, or `None` before its first present; a failed render is an
/// `Internal` error, never the previous frame passed off as current.
fn latest_frame(window: &PilotWindow) -> Handled<Option<Frame>> {
    if let Some(error) = window.render_error() {
        return Err(internal(format!("render failed: {error}")));
    }
    window
        .last_frame()
        .map_err(|error| internal(format!("render failed: {error}")))
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use gpui_kit::{PlatformWindow as _, Scene};

    use super::*;
    use crate::window::tests::flaky_readback_window;

    #[test]
    fn a_screenshot_errors_when_the_pending_readback_fails() {
        let failing = Rc::new(Cell::new(false));
        let window = flaky_readback_window(failing.clone());
        window.draw(&Scene::default());
        let first = latest_frame(&window).expect("no error").expect("a frame");
        // The next present renders on the GPU, but reading its pixels back fails.
        failing.set(true);
        window.draw(&Scene::default());
        match latest_frame(&window) {
            Err(error) => assert_eq!(error.code, ErrorCode::Internal, "{error:?}"),
            Ok(frame) => panic!(
                "a stale frame (seq {:?}, first was {}) passed off as current",
                frame.map(|frame| frame.seq),
                first.seq
            ),
        }
    }
}

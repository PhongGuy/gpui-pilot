//! The fixture app gpui-pilot drives in its tests: a counter, a text input, open and save
//! buttons that raise path prompts, a paste button that reads the clipboard, and the
//! timing and overlay fixtures the agent-ergonomics tests drive.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::base::Root;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{Select, SelectState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Disableable as _, IconName, TitleBar, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyWindowHandle, App, Bounds, DragMoveEvent, ElementId, Entity, ExternalPaths, GlobalElementId,
    InspectorElementId, Interactivity, KeyDownEvent, KeyUpEvent, LayoutId, Modifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, OperatingSystem, PathPromptOptions, Pixels,
    PromptLevel, QuitMode, Role, ScrollDelta, ScrollEvent, Subscription, Task, TestSupportExt as _,
    UniformListScrollHandle, Window, WindowAppearance, WindowDecorations, WindowHandle,
    WindowOptions, accesskit, canvas, div, fill, point, px, rgb, rgba, size, uniform_list,
};

gpui_kit::actions!(pilot_demo, [Pick]);

/// Side of a shape's resize handle, centred on its bottom-right corner.
pub const HANDLE: f32 = 8.;

/// One shape on the `--board` canvas, in board coordinates before the pan.
#[derive(Clone, Debug, PartialEq)]
pub struct Shape {
    pub id: &'static str,
    pub label: &'static str,
    /// A longer text published as the shape's accessibility description, if any.
    pub description: Option<&'static str>,
    pub role: Role,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub selected: bool,
    /// The author id of the resize handle drawn on the bottom-right corner, if any.
    pub handle: Option<&'static str>,
}

impl Shape {
    /// The handle's rectangle as `(x, y, w, h)`.
    pub fn handle_rect(&self) -> (f32, f32, f32, f32) {
        (
            self.x + self.w - HANDLE / 2.,
            self.y + self.h - HANDLE / 2.,
            HANDLE,
            HANDLE,
        )
    }
}

/// What a point on the board lands on: an index into `DemoView::shapes`.
enum BoardHit {
    Handle(usize),
    Shape(usize),
}

/// The board's shapes in push order, which is also paint order, bottom first.
fn board_shapes() -> Vec<Shape> {
    let shape = |id, label, role, (x, y, w, h), handle| Shape {
        id,
        label,
        description: None,
        role,
        x,
        y,
        w,
        h,
        selected: false,
        handle,
    };
    let mut shapes = vec![
        shape(
            "shape-1",
            "Frame",
            Role::Group,
            (20., 20., 200., 140.),
            Some("handle-1-se"),
        ),
        shape(
            "label-1",
            "Frame label",
            Role::Label,
            (60., 60., 120., 60.),
            None,
        ),
        shape(
            "shape-2",
            "Card B",
            Role::Group,
            (260., 20., 100., 80.),
            Some("handle-2-se"),
        ),
        shape(
            "shape-3",
            "Card C",
            Role::Group,
            (420., 20., 100., 80.),
            Some("handle-3-se"),
        ),
        shape(
            "shape-4",
            "Cover",
            Role::Group,
            (410., 10., 120., 100.),
            None,
        ),
    ];
    shapes[2].description = Some("The second card, with a longer text than its label");
    shapes
}

/// `n` (at least 3) shapes on a grid over the board, for `--board-shapes <n>`: the last covers
/// the centre of the one before it, and the first sits half off the board's left edge. Ids and
/// labels are leaked once at startup, since `Shape` holds `'static` strings.
pub fn grid_shapes(n: usize) -> Vec<Shape> {
    let n = n.max(3);
    let cols = ((n as f32 * 2.).sqrt().ceil() as usize).max(1);
    let rows = n.div_ceil(cols);
    let (cw, ch) = (600. / cols as f32, 300. / rows as f32);
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
    let mut shapes: Vec<Shape> = (0..n)
        .map(|i| Shape {
            id: leak(format!("shape-{i}")),
            label: leak(format!("Shape {i}")),
            description: None,
            role: Role::Group,
            x: (i % cols) as f32 * cw + cw * 0.1,
            y: (i / cols) as f32 * ch + ch * 0.1,
            w: cw * 0.8,
            h: ch * 0.8,
            selected: false,
            handle: None,
        })
        .collect();
    shapes[0].x = -shapes[0].w / 2.;
    let (under, last) = (shapes[n - 2].clone(), n - 1);
    shapes[last].x = under.x + under.w / 4.;
    shapes[last].y = under.y + under.h / 4.;
    shapes
}

/// Rows in the `--list` fixture, enough that a notch never reaches its end.
pub const LIST_ROWS: usize = 10_000;

pub struct DemoView {
    pub clicks: u32,
    /// On `--cached-views <always|unless-a11y>`, the window shows a `redraws` button labelled
    /// `Redraws N`, which redraws the root 200 ms after each click, and a cached child view holding a
    /// `cached` button.
    cached_views: Option<CachedViews>,
    cached_part: Option<Entity<CachedPart>>,
    redraws: u32,
    pub name: Entity<InputState>,
    /// A masked input, drawn only on `--secret`, as a password field.
    pub secret: Entity<InputState>,
    pub secret_form: bool,
    pub opened: Option<Vec<PathBuf>>,
    pub saved: Option<PathBuf>,
    pub pasted: Option<String>,
    pub debounced: bool,
    pub slow_done: bool,
    pub covered_clicks: u32,
    pub booted: bool,
    pub greeting: Option<String>,
    pub scrolled: bool,
    /// Wheel events seen with control held.
    pub zoom: u32,
    /// Window closes refused by `guard_close`.
    pub close_asks: u32,
    pub spinning: bool,
    pub dropped: u32,
    /// The paths of the latest external file drop on `files`.
    pub file_drops: Option<Vec<PathBuf>>,
    /// External drags that came over `files`, and those that left the window there.
    pub file_over: u32,
    pub file_exits: u32,
    /// An external drag is over `files` now.
    pub file_hovering: bool,
    /// The window's logical viewport size at the latest render, shown by `viewport`.
    pub viewport: (f32, f32),
    /// The modifiers the latest mouse down and mouse up carried, as `ctrl+shift`, empty for
    /// none; a new press clears the release, so a plain click shows nothing.
    pub down_mods: String,
    pub up_mods: String,
    /// The button held during the latest pointer move when it is not the left one, as
    /// `right`, so a right or middle drag (a pan) is observable.
    pub held: Option<String>,
    pub answer: Option<usize>,
    pub env: Entity<SelectState<Vec<EnvItem>>>,
    /// A Select of plain strings; since gpui-kit 1.0.0 its rows register themselves, named.
    pub plain: Entity<SelectState<Vec<gpui_kit::SharedString>>>,
    /// Where the count is kept across a relaunch; `None` keeps it in memory only.
    pub persist: Option<PathBuf>,
    /// The `--dir` folder that `Touch` writes into.
    pub dir: Option<PathBuf>,
    /// The `--dir` entry names, sorted and joined by ",", as read at configure.
    pub listing: Option<String>,
    /// The `--fetch` url, `http://<ip>:<port><path>`.
    pub fetch_url: Option<String>,
    /// `fetched: <body>` or `fetch failed` once a fetch has finished.
    pub fetched: Option<String>,
    /// `Some(reused)` on `--show-data`: whether the launch reused a kept data dir.
    pub data_reused: Option<bool>,
    /// On `--show-appearance`, the window shows its appearance as `Appearance light|dark`.
    pub show_appearance: bool,
    /// The last file prompt's error, `{e:#}`, once one resolved to `Err(e)`.
    pub prompt_error: Option<String>,
    /// On `--list`, the window shows only a `LIST_ROWS`-row `uniform_list`.
    pub list: bool,
    /// On `--big-value N`, the window shows only the `name` input and a `big` element whose
    /// accessibility value is N chars, the digit `i % 10` at char `i`.
    pub big_value: Option<gpui_kit::SharedString>,
    /// On `--board`, the window shows a `pan` button above a canvas whose shapes are published
    /// as accessibility leaves under the author ids in `shapes`.
    pub board: bool,
    pub shapes: Vec<Shape>,
    pub pan: (f32, f32),
    /// On `--board-shapes <n>`, the board clips its children. On `--board-autopan` the `pan`
    /// button instead starts panning the shapes on every frame, from `board_autopan`;
    /// `--board-autopan-now` pans from the first frame.
    board_clip: bool,
    board_autopan_armed: bool,
    board_autopan: Option<Instant>,
    /// The shape being resized and its size at the press, restored on Escape.
    resizing: Option<(usize, (f32, f32))>,
    /// Resizes committed by a left release and cancelled by Escape, and the pressed button
    /// the last resize move carried; the board takes focus on a handle press for Escape.
    resized: u32,
    cancelled: u32,
    moved: Option<&'static str>,
    board_focus: gpui_kit::FocusHandle,
    board_origin: Rc<Cell<gpui_kit::Point<Pixels>>>,
    /// The board's key events as `<keystroke>-down|up|repeat`, whether Space is down, the
    /// modifiers the latest pressed move carried, and the pointer a Space pan last saw.
    key_log: Vec<String>,
    space_down: bool,
    move_mods: Option<String>,
    panning: Option<gpui_kit::Point<Pixels>>,
    /// On `--popover`, the window shows only a click-opened kit popover over observed rows.
    pub popover: bool,
    /// Clicks on the popover's `pop-item`, and on any of the `under-*` rows below it.
    pub pop_clicks: u32,
    pub under_clicks: u32,
    /// On `--context-menu`, the window shows only a focused element and a right-click kit
    /// context menu target, as Apinata's sidebar tree; `ctx_clicks` counts its `Rename` item.
    pub context_menu: bool,
    pub ctx_clicks: u32,
    /// On `--stacked-dialogs <defer|direct>`, the window shows only a `dlg-open-a` button.
    /// Dialog A has a tall scrollable body and a `dlg-open-b` button that opens Dialog B on top,
    /// as `OpenB` says; B shows a `dlg-b-mark` button. `None` is off.
    pub stacked_dialogs: Option<OpenB>,
    pub dlg_b_clicks: u32,
    /// On `--select-in-dialog`, the window shows only a `sid-open` button opening a kit
    /// Dialog that holds the plain-string `sid-select`, whose popup is deferred to the root.
    pub select_in_dialog: bool,
    /// On `--a11y-rows`, the window shows only `ar-list`, an unregistered list of three
    /// unregistered ListItem rows that only GPUI's accessibility tree carries.
    pub a11y_rows: bool,
    /// On `--live-region`, the window shows only `live-box` holding a kit LiveRegion with
    /// `live_text`, and `live-set` / `live-clear` buttons that set it to `Saved 3 files` or empty.
    pub live_region: bool,
    /// The LiveRegion's current text; empty gives its node no name or value.
    pub live_text: String,
    pub dialog_select: Entity<SelectState<Vec<gpui_kit::SharedString>>>,
    ctx_focus: gpui_kit::FocusHandle,
    focus_ctx_pending: bool,
    /// On `--render-delay-ms <n>`, each render sleeps this long first, a slow app's frame.
    pub render_delay: Option<Duration>,
    /// On `--slow-phase <render|prepaint|paint:MS>`, each draw sleeps this long in that phase:
    /// at the top of render, or in a canvas the `--list` view adds for prepaint and paint.
    pub slow_phase: Option<(SlowPhase, Duration)>,
    /// On `--quads <opaque|translucent:N>`, the window shows only that many plain quads.
    pub quads: Option<Quads>,
    /// On `--late-paint-ms <n>`, a `repaint` click shows a pending label at once and counts
    /// `repaints` only `n` ms later, an app whose content lands frames after its input.
    pub late_paint: Option<Duration>,
    pub repaints: u32,
    pub repainting: bool,
    /// On `--ticker-ms <n>`, a `ticker` click shows `Running N.N s` refreshed every 100 ms
    /// for `n` ms, then `Done`, an app that stops repainting once its work ends.
    pub ticker: Option<Duration>,
    pub ticker_label: String,
    /// On `--ticker-heavy <n>`, the `Done` frame also draws `n` text cells, a result grid.
    pub ticker_heavy: usize,
    /// Line wheel events the list has seen, and the sum of their `y` in lines.
    pub wheels: u32,
    pub wheel_lines: f32,
    list_scroll: UniformListScrollHandle,
    /// On `--notes-bytes N`, the window shows only a `notes` textarea seeded with N ASCII
    /// bytes at the first render, and a `secret-notes` textarea with the password role.
    notes: Entity<TextareaState>,
    secret_notes: Entity<TextareaState>,
    notes_form: bool,
    notes_seed: Option<usize>,
    /// On `--compose`, the window shows only the `compose` textarea, an `Elsewhere` button and
    /// a `compose-probe` button labelled `compose_line`.
    compose: bool,
    compose_text: Entity<TextareaState>,
    /// Key-downs the compose fixture saw, so a commit sent as text shows no key.
    pub compose_keys: u32,
    /// What the activation observer last saw: the window's active state and a live mark.
    compose_seen: Option<(bool, bool)>,
    /// Whether the textarea was composing when `Elsewhere` was pressed.
    compose_press: Option<bool>,
    _activation: Subscription,
    /// On `--enter-form`, the window shows only a single-line `line` input, a `next` input
    /// that Enter in `line` focuses, and an `enter-probe` button labelled `enters=N`, then a
    /// `chat` textarea that submits on unshifted Enter and a `submit-probe` button labelled
    /// `submits=N`.
    enter_form: bool,
    enter_line: Entity<InputState>,
    enter_next: Entity<InputState>,
    pub enters: u32,
    _enter: Subscription,
    enter_chat: Entity<TextareaState>,
    pub submits: u32,
    _submit: Subscription,
}

/// How the stacked-dialogs fixture opens Dialog B from Dialog A's button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenB {
    /// From `window.defer`, after the click's handlers finish.
    Deferred,
    /// Straight from the click handler.
    Direct,
}

/// Which GPUI draw phase `--slow-phase` sleeps in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlowPhase {
    Render,
    Prepaint,
    Paint,
}

/// Reads `--slow-phase`'s `render|prepaint|paint:MS`; `None` on anything else.
pub fn parse_slow_phase(value: &str) -> Option<(SlowPhase, Duration)> {
    let (phase, ms) = value.split_once(':')?;
    let phase = match phase {
        "render" => SlowPhase::Render,
        "prepaint" => SlowPhase::Prepaint,
        "paint" => SlowPhase::Paint,
        _ => return None,
    };
    Some((phase, Duration::from_millis(ms.parse().ok()?)))
}

/// Whether `--quads`' quads are opaque or translucent (alpha below 1 takes the translucent
/// pipeline).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuadFill {
    Opaque,
    Translucent,
}

/// `--quads`' load: `count` quads of `QUAD_W` by `QUAD_H` on an opaque window-filling background.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quads {
    pub fill: QuadFill,
    pub count: usize,
}

pub const QUAD_W: f32 = 64.;
pub const QUAD_H: f32 = 40.;

/// Reads `--quads`' `opaque|translucent:N`; `None` on anything else.
pub fn parse_quads(value: &str) -> Option<Quads> {
    let (fill, count) = value.split_once(':')?;
    let fill = match fill {
        "opaque" => QuadFill::Opaque,
        "translucent" => QuadFill::Translucent,
        _ => return None,
    };
    Some(Quads {
        fill,
        count: count.parse().ok()?,
    })
}

/// The drag payload: dropping it on the `dropzone` button counts one drop.
pub struct Chip;

/// What follows the pointer while a `Chip` is dragged.
struct ChipGhost;

impl Render for ChipGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().child("Chip")
    }
}

/// One row of the `env` Select.
#[derive(Clone)]
pub struct EnvItem(pub gpui_kit::SharedString);

// Select rows are drawn by gpui-component without `.test_support()`, so the row content
// registers itself; a click at its centre bubbles to the row's click handler.
impl gpui_kit::component::searchable_list::SearchableListItem for EnvItem {
    type Value = gpui_kit::SharedString;
    fn title(&self) -> gpui_kit::SharedString {
        self.0.clone()
    }
    fn value(&self) -> &Self::Value {
        &self.0
    }
    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        div()
            .id(gpui_kit::SharedString::from(format!(
                "env-option-{}",
                self.0
            )))
            .test_support()
            .child(self.0.clone())
    }
}

pub fn init(cx: &mut App) {
    gpui_kit::init(cx);
}

/// Opens the demo window; the platform decides its size and scale. `PILOT_DEMO_CSD=1` asks
/// for client-side decorations, so `Root` pads the content by its shadow inset as in Apinata.
/// The window opens asynchronously; the task resolves once it is open.
pub fn open(cx: &mut App) -> Task<anyhow::Result<(WindowHandle<Root>, Entity<DemoView>)>> {
    // GPUI's build closure is `'static`, so the view comes back through a shared slot.
    let demo = Rc::new(Cell::new(None));
    let options = match std::env::var("PILOT_DEMO_CSD").as_deref() {
        Ok("1") => WindowOptions {
            window_decorations: Some(WindowDecorations::Client),
            ..WindowOptions::default()
        },
        _ => WindowOptions::default(),
    };
    let window = cx.open_window(options, {
        let demo = demo.clone();
        move |window, cx| {
            let view = cx.new(|cx| DemoView::new(window, cx));
            demo.set(Some(view.clone()));
            cx.new(|cx| Root::new(view, window, cx))
        }
    });
    cx.spawn(async move |_| {
        let window = window.await?;
        let demo = demo
            .take()
            .expect("open_window builds the root view before it resolves");
        Ok((window, demo))
    })
}

/// The held modifiers as `ctrl+alt+shift+super`, empty when none.
fn modifier_names(modifiers: Modifiers) -> String {
    [
        (modifiers.control, "ctrl"),
        (modifiers.alt, "alt"),
        (modifiers.shift, "shift"),
        (modifiers.platform, "super"),
    ]
    .into_iter()
    .filter_map(|(held, name)| held.then_some(name))
    .collect::<Vec<_>>()
    .join("+")
}

impl DemoView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let compose_text = cx.new(|cx| TextareaState::new(window, cx));
        let activation = cx.observe_window_activation(window, |view: &mut Self, window, cx| {
            view.compose_seen = Some((
                window.is_window_active(),
                view.compose_text.read(cx).is_composing(),
            ));
            cx.notify();
        });
        let enter_line = cx.new(|cx| InputState::new(window, cx));
        let enter_next = cx.new(|cx| InputState::new(window, cx));
        let enter = cx.subscribe_in(
            &enter_line,
            window,
            |view: &mut Self, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    view.enters += 1;
                    view.enter_next
                        .update(cx, |next, cx| next.focus(window, cx));
                    cx.notify();
                }
            },
        );
        let enter_chat = cx.new(|cx| TextareaState::new(window, cx).submit_on_enter(true));
        let submit = cx.subscribe_in(
            &enter_chat,
            window,
            |view: &mut Self, _, event: &InputEvent, _, cx| {
                // Shift-Enter is the kit's line break, so only an unshifted press submits.
                if let InputEvent::PressEnter { shift: false, .. } = event {
                    view.submits += 1;
                    cx.notify();
                }
            },
        );
        Self {
            clicks: 0,
            cached_views: None,
            cached_part: None,
            redraws: 0,
            name: cx.new(|cx| InputState::new(window, cx)),
            secret: cx.new(|cx| InputState::new(window, cx).masked(true)),
            secret_form: false,
            opened: None,
            saved: None,
            pasted: None,
            debounced: false,
            slow_done: false,
            covered_clicks: 0,
            booted: false,
            greeting: None,
            scrolled: false,
            zoom: 0,
            close_asks: 0,
            spinning: false,
            dropped: 0,
            file_drops: None,
            file_over: 0,
            file_exits: 0,
            file_hovering: false,
            viewport: (0., 0.),
            down_mods: String::new(),
            up_mods: String::new(),
            held: None,
            answer: None,
            persist: None,
            dir: None,
            listing: None,
            fetch_url: None,
            fetched: None,
            data_reused: None,
            show_appearance: false,
            prompt_error: None,
            list: false,
            big_value: None,
            board: false,
            shapes: board_shapes(),
            pan: (0., 0.),
            board_clip: false,
            board_autopan_armed: false,
            board_autopan: None,
            resizing: None,
            resized: 0,
            cancelled: 0,
            moved: None,
            board_focus: cx.focus_handle(),
            board_origin: Rc::new(Cell::new(gpui_kit::Point::default())),
            key_log: Vec::new(),
            space_down: false,
            move_mods: None,
            panning: None,
            popover: false,
            pop_clicks: 0,
            under_clicks: 0,
            context_menu: false,
            ctx_clicks: 0,
            stacked_dialogs: None,
            dlg_b_clicks: 0,
            select_in_dialog: false,
            a11y_rows: false,
            live_region: false,
            live_text: String::new(),
            dialog_select: cx.new(|cx| {
                SelectState::new(
                    vec!["red".into(), "green".into(), "blue".into()],
                    None,
                    window,
                    cx,
                )
            }),
            ctx_focus: cx.focus_handle(),
            focus_ctx_pending: false,
            render_delay: None,
            slow_phase: None,
            quads: None,
            late_paint: None,
            repaints: 0,
            repainting: false,
            ticker: None,
            ticker_label: "Ticker".into(),
            ticker_heavy: 0,
            wheels: 0,
            wheel_lines: 0.,
            list_scroll: UniformListScrollHandle::new(),
            notes: cx.new(|cx| TextareaState::new(window, cx)),
            secret_notes: cx.new(|cx| TextareaState::new(window, cx)),
            notes_form: false,
            notes_seed: None,
            compose: false,
            compose_text,
            compose_keys: 0,
            compose_seen: None,
            compose_press: None,
            _activation: activation,
            enter_form: false,
            enter_line,
            enter_next,
            enters: 0,
            _enter: enter,
            enter_chat,
            submits: 0,
            _submit: submit,
            env: cx.new(|cx| {
                SelectState::new(
                    vec![EnvItem("dev".into()), EnvItem("prod".into())],
                    None,
                    window,
                    cx,
                )
            }),
            plain: cx.new(|cx| {
                SelectState::new(
                    vec!["red".into(), "green".into(), "blue".into()],
                    None,
                    window,
                    cx,
                )
            }),
        }
    }

    /// Keeps the count in `path` from now on, starting from the count saved there when it
    /// parses, else from 0.
    pub fn persist_to(&mut self, path: PathBuf) {
        self.clicks = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0);
        self.persist = Some(path);
    }

    /// Applies the `--list`, `--popover`, `--board`, `--board-autopan`, `--board-autopan-now`,
    /// `--context-menu`, `--compose`, `--enter-form`, `--select-in-dialog` and `--secret` flags
    /// and the `--dir <path>`, `--fetch <url>`, `--board-shapes <n>`, `--render-delay-ms <n>`,
    /// `--late-paint-ms <n>`, `--ticker-ms <n>`, `--ticker-heavy <n>`, `--notes-bytes <n>`,
    /// `--slow-phase <render|prepaint|paint:MS>`, `--quads <opaque|translucent:N>` and
    /// `--cached-views <mode>` pairs from `args`; unknown args are ignored.
    pub fn configure(&mut self, args: &[String]) {
        if args.iter().any(|arg| arg == "--list") {
            self.list = true;
        }
        if args.iter().any(|arg| arg == "--popover") {
            self.popover = true;
        }
        if args.iter().any(|arg| arg == "--board") {
            self.board = true;
        }
        if args.iter().any(|arg| arg == "--board-autopan") {
            self.board = true;
            self.board_autopan_armed = true;
        }
        if args.iter().any(|arg| arg == "--board-autopan-now") {
            self.board = true;
            self.board_autopan_armed = true;
            self.board_autopan = Some(Instant::now());
        }
        if args.iter().any(|arg| arg == "--secret") {
            self.secret_form = true;
        }
        if args.iter().any(|arg| arg == "--compose") {
            self.compose = true;
        }
        if args.iter().any(|arg| arg == "--enter-form") {
            self.enter_form = true;
        }
        if args.iter().any(|arg| arg == "--select-in-dialog") {
            self.select_in_dialog = true;
        }
        if args.iter().any(|arg| arg == "--a11y-rows") {
            self.a11y_rows = true;
        }
        if args.iter().any(|arg| arg == "--live-region") {
            self.live_region = true;
        }
        if args.iter().any(|arg| arg == "--context-menu") {
            self.context_menu = true;
            self.focus_ctx_pending = true;
        }
        for pair in args.windows(2) {
            match pair[0].as_str() {
                "--dir" => {
                    let dir = PathBuf::from(&pair[1]);
                    self.listing = Some(match list_dir(&dir) {
                        Ok(names) => names,
                        Err(e) => format!("unreadable ({e})"),
                    });
                    self.dir = Some(dir);
                }
                "--fetch" => self.fetch_url = Some(pair[1].clone()),
                "--board-shapes" => {
                    if let Ok(n) = pair[1].parse() {
                        self.board = true;
                        self.board_clip = true;
                        self.shapes = grid_shapes(n);
                    }
                }
                "--big-value" => {
                    let len: usize = pair[1].parse().unwrap_or(0);
                    let text: String = (0..len)
                        .map(|i| char::from(b'0' + (i % 10) as u8))
                        .collect();
                    self.big_value = Some(text.into());
                }
                "--notes-bytes" => {
                    self.notes_form = true;
                    self.notes_seed = pair[1].parse().ok();
                }
                "--render-delay-ms" => {
                    self.render_delay = pair[1].parse().ok().map(Duration::from_millis);
                }
                "--slow-phase" => self.slow_phase = parse_slow_phase(&pair[1]),
                "--quads" => self.quads = parse_quads(&pair[1]),
                "--late-paint-ms" => {
                    self.late_paint = pair[1].parse().ok().map(Duration::from_millis);
                }
                "--cached-views" => {
                    self.cached_views = match pair[1].as_str() {
                        "always" => Some(CachedViews::Always),
                        "unless-a11y" => Some(CachedViews::UnlessA11y),
                        _ => None,
                    };
                }
                "--stacked-dialogs" => {
                    self.stacked_dialogs = match pair[1].as_str() {
                        "defer" => Some(OpenB::Deferred),
                        "direct" => Some(OpenB::Direct),
                        _ => None,
                    };
                }
                "--ticker-heavy" => self.ticker_heavy = pair[1].parse().unwrap_or(0),
                "--ticker-ms" => {
                    self.ticker = pair[1].parse().ok().map(Duration::from_millis);
                }
                _ => {}
            }
        }
    }

    /// Fetches `fetch_url` off the UI thread and shows the body, or `fetch failed`.
    fn fetch(&mut self, cx: &mut Context<Self>) {
        let Some(url) = self.fetch_url.clone() else {
            return;
        };
        let reply = cx.background_spawn(async move { http_get(&url) });
        cx.spawn(async move |this, cx| {
            let fetched = match reply.await {
                Ok(body) => format!("fetched: {}", body.trim()),
                Err(e) => {
                    eprintln!("pilot-demo: fetch failed: {e}");
                    "fetch failed".to_string()
                }
            };
            this.update(cx, |view, cx| {
                view.fetched = Some(fetched);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The list's scroll offset y in logical px, negative once scrolled down.
    pub fn list_offset(&self) -> f32 {
        f32::from(self.list_scroll.0.borrow().base_handle.offset().y)
    }

    pub fn secret_text(&self, cx: &App) -> String {
        self.secret.read(cx).value().to_string()
    }

    pub fn name_text(&self, cx: &App) -> String {
        self.name.read(cx).value().to_string()
    }

    /// One line of observable state, printed by the windowed binary on every change.
    pub fn state_line(&self, cx: &App) -> String {
        let scrolled = if self.scrolled { " scrolled" } else { "" };
        let mut line = format!(
            "clicks={} name={:?}{scrolled}",
            self.clicks,
            self.name_text(cx)
        );
        // Appended only when set, so the lines older tests match exactly stay unchanged.
        if let Some(paths) = &self.opened {
            line.push_str(&format!(" opened={paths:?}"));
        }
        if let Some(path) = &self.saved {
            line.push_str(&format!(" saved={path:?}"));
        }
        if let Some(text) = &self.pasted {
            line.push_str(&format!(" pasted={text:?}"));
        }
        if self.dropped > 0 {
            line.push_str(&format!(" dropped={}", self.dropped));
        }
        if let Some(paths) = &self.file_drops {
            line.push_str(&format!(" files={paths:?}"));
        }
        if self.file_over > 0 {
            line.push_str(&format!(
                " file_over={} file_exits={}",
                self.file_over, self.file_exits
            ));
        }
        if !self.down_mods.is_empty() || !self.up_mods.is_empty() {
            line.push_str(&format!(" down={} up={}", self.down_mods, self.up_mods));
        }
        if let Some(button) = &self.held {
            line.push_str(&format!(" held={button}"));
        }
        if let Some(n) = self.answer {
            line.push_str(&format!(" answer={n}"));
        }
        if self.zoom > 0 {
            line.push_str(&format!(" zoom={}", self.zoom));
        }
        if self.close_asks > 0 {
            line.push_str(&format!(" close_asks={}", self.close_asks));
        }
        if let Some(text) = &self.fetched {
            line.push_str(&format!(" fetched={text:?}"));
        }
        if self.wheels > 0 {
            line.push_str(&format!(
                " wheels={} lines={}",
                self.wheels, self.wheel_lines
            ));
        }
        if let Some(button) = self.moved {
            line.push_str(&format!(
                " resized={} cancelled={} moved={button}",
                self.resized, self.cancelled
            ));
        }
        if !self.key_log.is_empty() {
            line.push_str(&format!(" keys={}", self.key_log.join(",")));
        }
        if let Some(names) = &self.move_mods {
            line.push_str(&format!(" move_mods={names}"));
        }
        if self.pan != (0., 0.) {
            line.push_str(&format!(" pan={:.0},{:.0}", self.pan.0, self.pan.1));
        }
        line
    }

    /// Asks for one file, or with `directories` for one folder, and stores it in `opened`.
    fn pick_open(&mut self, directories: bool, cx: &mut Context<Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: !directories,
            directories,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            match answer.await {
                Ok(Ok(Some(paths))) => this.update(cx, |view, cx| {
                    view.opened = Some(paths);
                    cx.notify();
                }),
                Ok(Err(e)) => this.update(cx, |view, cx| view.fail_prompt(e, cx)),
                _ => Ok(()),
            }
            .ok();
        })
        .detach();
    }

    /// Raises a GPUI prompt and stores the chosen button's index in `answer`.
    fn ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let reply = window.prompt(
            PromptLevel::Warning,
            "Delete the chip?",
            Some("This cannot be undone."),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if let Ok(index) = reply.await {
                this.update(cx, |view, cx| {
                    view.answer = Some(index);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    /// Shows the `late` button 100 ms after a click, as a debounced search would.
    fn debounce(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            this.update(cx, |view, cx| {
                view.debounced = true;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Paints the pending label now and the next count after `late_paint`, so one click
    /// produces two frames that far apart.
    fn repaint(&mut self, cx: &mut Context<Self>) {
        let Some(delay) = self.late_paint else {
            return;
        };
        self.repainting = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |view, cx| {
                view.repaints += 1;
                view.repainting = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Relabels `ticker` with the elapsed time every 100 ms until `ticker` has passed, then
    /// shows `Done` and stops notifying.
    fn tick(&mut self, cx: &mut Context<Self>) {
        let Some(total) = self.ticker else {
            return;
        };
        let started = std::time::Instant::now();
        self.ticker_label = "Running 0.0 s".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let elapsed = started.elapsed();
                let done = elapsed >= total;
                let alive = this
                    .update(cx, |view, cx| {
                        view.ticker_label = if done {
                            "Done".into()
                        } else {
                            format!("Running {:.1} s", elapsed.as_secs_f32())
                        };
                        cx.notify();
                    })
                    .is_ok();
                if done || !alive {
                    break;
                }
            }
        })
        .detach();
    }

    /// Sets `booted` after a 150 ms executor timer, which settle counts as pending work.
    pub fn boot(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            this.update(cx, |view, cx| {
                view.booted = true;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Reveals `slow-done` after a plain thread finishes, work settle cannot see; only the
    /// task awaiting the channel lives on the executor.
    fn slow(&mut self, cx: &mut Context<Self>) {
        let (done, finished) = futures::channel::oneshot::channel();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            done.send(()).ok();
        });
        cx.spawn(async move |this, cx| {
            if finished.await.is_ok() {
                this.update(cx, |view, cx| {
                    view.slow_done = true;
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    /// Shows a file prompt's error in the `prompt-error` readout.
    fn fail_prompt(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        self.prompt_error = Some(format!("{error:#}"));
        cx.notify();
    }

    fn pick_save(&mut self, cx: &mut Context<Self>) {
        let answer = cx.prompt_for_new_path(&std::env::temp_dir(), Some("demo.txt"));
        cx.spawn(async move |this, cx| {
            match answer.await {
                Ok(Ok(Some(path))) => this.update(cx, |view, cx| {
                    view.saved = Some(path);
                    cx.notify();
                }),
                Ok(Err(e)) => this.update(cx, |view, cx| view.fail_prompt(e, cx)),
                _ => Ok(()),
            }
            .ok();
        })
        .detach();
    }
}

/// The entry names of `dir`, sorted and joined by ",".
fn list_dir(dir: &std::path::Path) -> std::io::Result<String> {
    let mut names = std::fs::read_dir(dir)?
        .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<std::io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names.join(","))
}

/// A bare HTTP/1.0 GET of `http://<ip>:<port><path>`, returning the body of a 200 reply.
fn http_get(url: &str) -> anyhow::Result<String> {
    use std::io::{Read as _, Write as _};
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow::anyhow!("not an http:// url: {url}"))?;
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let path = if path.is_empty() { "/" } else { path };
    let address: std::net::SocketAddr = host.parse()?;
    let timeout = Duration::from_secs(5);
    let mut stream = std::net::TcpStream::connect_timeout(&address, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    // One write, so a server that reads the request once and closes sees all of it; leftover
    // unread bytes would make its close a reset.
    let request = format!("GET {path} HTTP/1.0\r\nHost: {host}\r\n\r\n");
    stream.write_all(request.as_bytes())?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    let (head, body) = reply
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("no header end in the reply"))?;
    let status = head.lines().next().unwrap_or_default();
    anyhow::ensure!(status.split(' ').nth(1) == Some("200"), "status {status:?}");
    Ok(body.to_string())
}

/// Routes the window's close through a prompt: each should-close counts one ask and returns
/// false; unless a close prompt is already open it asks "Discard unsaved changes?" with
/// buttons ["Discard", "Cancel"] at PromptLevel::Warning, and Discard removes the window.
pub fn guard_close(demo: Entity<DemoView>, window: &mut Window, cx: &mut App) {
    // Set while the prompt is up, so a repeated close counts but raises no second prompt.
    let asking = Rc::new(Cell::new(false));
    window.on_window_should_close(cx, move |window, cx| {
        demo.update(cx, |view, cx| {
            view.close_asks += 1;
            cx.notify();
        });
        if asking.replace(true) {
            return false;
        }
        let reply = window.prompt(
            PromptLevel::Warning,
            "Discard unsaved changes?",
            None,
            &["Discard", "Cancel"],
            cx,
        );
        let asking = asking.clone();
        window
            .spawn(cx, async move |cx| {
                // A prompt dismissed unanswered errs, which keeps the window like Cancel.
                let answer = reply.await;
                asking.set(false);
                if answer == Ok(0) {
                    cx.update(|window, _| window.remove_window()).ok();
                }
            })
            .detach();
        false
    });
}

/// Lends `StatefulInteractiveElement` methods such as `on_drag` to widgets, like `Button`, that lack it.
pub struct Draggable<E>(pub E);

impl<E: InteractiveElement> InteractiveElement for Draggable<E> {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.0.interactivity()
    }
}

impl<E: InteractiveElement> StatefulInteractiveElement for Draggable<E> {}

/// Reports a plain element as disabled to accessibility, as kit controls do for themselves, so
/// tests can check how actions treat a disabled drag source. Everything else delegates.
pub struct AriaDisabled<E>(pub E);

impl<E: InteractiveElement> InteractiveElement for AriaDisabled<E> {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.0.interactivity()
    }
}

impl<E: Element> Element for AriaDisabled<E> {
    type RequestLayoutState = E::RequestLayoutState;
    type PrepaintState = E::PrepaintState;

    fn id(&self) -> Option<ElementId> {
        self.0.id()
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        self.0.source_location()
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.0.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.0
            .prepaint(id, inspector_id, bounds, layout, window, cx)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.0
            .paint(id, inspector_id, bounds, layout, prepaint, window, cx)
    }

    fn a11y_role(&self) -> Option<accesskit::Role> {
        self.0.a11y_role()
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        self.0.write_a11y_info(node);
        node.set_disabled();
    }
}

/// How `--cached-views` draws its child view: `Always` cached, the naive pattern whose reused
/// frames drop the child's a11y nodes, or cached only while accessibility is off.
#[derive(Clone, Copy, Debug)]
enum CachedViews {
    Always,
    UnlessA11y,
}

/// The `--cached-views` child: one `cached` button that counts a click on the demo.
struct CachedPart {
    demo: gpui_kit::WeakEntity<DemoView>,
}

impl Render for CachedPart {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let demo = self.demo.clone();
        div().size_full().child(
            Button::new("cached")
                .accessibility_id("cached")
                .label("Cached")
                .on_click(move |_, _, cx| {
                    demo.update(cx, |view, cx| {
                        view.clicks += 1;
                        cx.notify();
                    })
                    .ok();
                }),
        )
    }
}

impl DemoView {
    /// The `--cached-views` window. A `redraws` click notifies only the root 200 ms later, so
    /// that frame re-renders it while the child's cache key holds; a startup timer would race
    /// the `refresh()` that a resize or a11y activation runs, which bypasses every cache.
    fn cached_fixture(
        &mut self,
        mode: CachedViews,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let part = match &self.cached_part {
            Some(part) => part.clone(),
            None => {
                let demo = cx.entity().downgrade();
                let part = cx.new(|_| CachedPart { demo });
                self.cached_part = Some(part.clone());
                part
            }
        };
        // A reused cached frame pushes no a11y nodes, so a screen reader (or the session's
        // AT-SPI tree) would lose the child; draw it fresh whenever accessibility is on.
        let cache = match mode {
            CachedViews::Always => true,
            CachedViews::UnlessA11y => !window.is_a11y_active(),
        };
        let child = gpui_kit::AnyView::from(part);
        let child = if cache {
            child
                .cached(gpui_kit::StyleRefinement::default().size_full())
                .into_any_element()
        } else {
            child.into_any_element()
        };
        v_flex()
            .size_full()
            .child(
                Button::new("redraws")
                    .accessibility_id("redraws")
                    .label(format!("Redraws {}", self.redraws))
                    .on_click(cx.listener(|_: &mut Self, _, _, cx| {
                        // The click's own mouse-up refreshes the window, which bypasses every
                        // cache, so the redraw that reuses the child comes a beat later.
                        cx.spawn(async move |this, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(200))
                                .await;
                            this.update(cx, |view, cx| {
                                view.redraws += 1;
                                cx.notify();
                            })
                            .ok();
                        })
                        .detach();
                    })),
            )
            // A registered backdrop drawn before the child and under all of it: a point on the
            // Cached button lies in both, so its hit needs the child's own a11y nodes to rank.
            .child(
                div()
                    .id("cached-frame")
                    .relative()
                    .size_full()
                    .child(
                        div()
                            .id("cached-backdrop")
                            .test_support()
                            .role(Role::Group)
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full(),
                    )
                    .child(child),
            )
    }
}

impl Render for DemoView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(delay) = self.render_delay {
            std::thread::sleep(delay);
        }
        if let Some((SlowPhase::Render, delay)) = self.slow_phase {
            std::thread::sleep(delay);
        }
        let viewport = window.viewport_size();
        self.viewport = (viewport.width.into(), viewport.height.into());
        if let Some(mode) = self.cached_views {
            return self.cached_fixture(mode, window, cx).into_any_element();
        }
        if let Some(Quads { fill, count }) = self.quads {
            // Plain unclipped divs: each paints one quad over its own bounds, which a GPU
            // fragment count can then be checked against.
            let colour = match fill {
                QuadFill::Opaque => rgb(0x3060c0),
                QuadFill::Translucent => rgba(0x3060c080),
            };
            return div()
                .size_full()
                .bg(rgb(0x202020))
                .children((0..count).map(|i| {
                    div()
                        .absolute()
                        .left(px((i % 10) as f32 * QUAD_W))
                        .top(px((i / 10 % 10) as f32 * QUAD_H))
                        .w(px(QUAD_W))
                        .h(px(QUAD_H))
                        .bg(colour)
                }))
                .into_any_element();
        }
        if self.list {
            // The list's own scroll listener never stops propagation, so this wrapper sees
            // every wheel event too and counts the line ones a real wheel notch produces.
            return div()
                .size_full()
                .on_scroll(cx.listener(|view: &mut Self, event: &ScrollEvent, _, cx| {
                    if let ScrollDelta::Lines(lines) = event.delta {
                        view.wheels += 1;
                        view.wheel_lines += lines.y;
                        cx.notify();
                    }
                }))
                .child(
                    uniform_list("list", LIST_ROWS, |rows, _, _| {
                        rows.map(|i| div().h(px(24.)).child(format!("row {i}")))
                            .collect()
                    })
                    .track_scroll(&self.list_scroll)
                    .size_full(),
                )
                // A 1 px canvas sleeps in the phase `--slow-phase` names, so that phase alone
                // grows on every drawn frame.
                .when_some(self.slow_phase, |this, (phase, delay)| {
                    let sleep_in = move |wanted| {
                        if phase == wanted {
                            std::thread::sleep(delay);
                        }
                    };
                    this.child(
                        canvas(
                            move |_, _, _| sleep_in(SlowPhase::Prepaint),
                            move |_, (), _, _| sleep_in(SlowPhase::Paint),
                        )
                        .absolute()
                        .size(px(1.)),
                    )
                })
                .into_any_element();
        }
        if self.popover {
            return self.popover_fixture(cx).into_any_element();
        }
        if let Some(open) = self.stacked_dialogs {
            return self.stacked_dialogs_fixture(open, cx).into_any_element();
        }
        if self.select_in_dialog {
            return self.select_in_dialog_fixture().into_any_element();
        }
        if self.a11y_rows {
            return self.a11y_rows_fixture().into_any_element();
        }
        if self.live_region {
            return self.live_region_fixture(cx).into_any_element();
        }
        if self.board {
            return self.board_fixture(window, cx).into_any_element();
        }
        if self.compose {
            return self.compose_fixture(cx).into_any_element();
        }
        if self.notes_form {
            return self.notes_fixture(window, cx).into_any_element();
        }
        if self.enter_form {
            return self.enter_fixture().into_any_element();
        }
        if let Some(value) = self.big_value.clone() {
            return v_flex()
                .size_full()
                .child(Input::new(&self.name).id("name").accessibility_id("name"))
                .child(
                    div()
                        .id("big")
                        .test_support()
                        .aria_value(value)
                        .h(px(40.))
                        .w_full()
                        .child("big value"),
                )
                .into_any_element();
        }
        if self.context_menu {
            return self.context_menu_fixture(window, cx).into_any_element();
        }
        let paste = cx.listener(|view: &mut Self, _, _, cx| {
            view.pasted = cx.read_from_clipboard().and_then(|item| item.text());
            cx.notify();
        });
        v_flex()
            .size_full()
            // Capture phase, so a press or release is seen whatever element handles it; they
            // record the modifiers that arrived with the event.
            .capture_any_mouse_down(cx.listener(
                |view: &mut Self, event: &MouseDownEvent, _, cx| {
                    view.down_mods = modifier_names(event.modifiers);
                    view.up_mods.clear();
                    cx.notify();
                },
            ))
            .capture_any_mouse_up(cx.listener(|view: &mut Self, event: &MouseUpEvent, _, cx| {
                view.up_mods = modifier_names(event.modifiers);
                cx.notify();
            }))
            .on_mouse_move(
                cx.listener(|view: &mut Self, event: &MouseMoveEvent, _, cx| {
                    let held = match event.pressed_button {
                        Some(MouseButton::Right) => "right",
                        Some(MouseButton::Middle) => "middle",
                        _ => return,
                    };
                    if view.held.as_deref() != Some(held) {
                        view.held = Some(held.to_owned());
                        cx.notify();
                    }
                }),
            )
            // A control wheel counts a zoom, as an app's ctrl+scroll would; otherwise only the
            // first wheel event notifies, so the observer prints one new state line.
            .on_scroll(cx.listener(|view: &mut Self, event: &ScrollEvent, _, cx| {
                if event.modifiers.control {
                    view.zoom += 1;
                    cx.notify();
                } else if !view.scrolled {
                    view.scrolled = true;
                    cx.notify();
                }
            }))
            .p(px(16.))
            .gap(px(8.))
            .child(div().child(format!("clicks: {}", self.clicks)))
            .child(
                Button::new("count")
                    .accessibility_id("count")
                    .primary()
                    .label("Count")
                    .tooltip("Count")
                    .on_click(cx.listener(|view: &mut Self, _, _, cx| {
                        view.clicks += 1;
                        if let Some(path) = &view.persist {
                            std::fs::write(path, view.clicks.to_string())
                                .expect("write the persisted count");
                        }
                        cx.notify();
                    })),
            )
            .child(Input::new(&self.name).id("name").accessibility_id("name"))
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(Button::new("open").label("Open").on_click(
                        cx.listener(|view: &mut Self, _, _, cx| view.pick_open(false, cx)),
                    ))
                    .child(
                        Button::new("save")
                            .label("Save")
                            .on_click(cx.listener(|view: &mut Self, _, _, cx| view.pick_save(cx))),
                    )
                    .child(Button::new("paste").label("Paste").on_click(paste))
                    .child(
                        Button::new("debounce")
                            .label("Later")
                            .on_click(cx.listener(|view: &mut Self, _, _, cx| view.debounce(cx))),
                    )
                    .child(Button::new("folder").label("Folder").on_click(
                        cx.listener(|view: &mut Self, _, _, cx| view.pick_open(true, cx)),
                    ))
                    // GPUI's own tooltip, unlike the kit Button's managed one, hides in
                    // keyboard modality, as an app's plain `div().tooltip` does; after the
                    // others, so they keep their positions.
                    .child(
                        div()
                            .id("tipped")
                            .role(Role::Button)
                            .aria_label("Tipped")
                            .child("Tipped")
                            .tooltip(|window, cx| Tooltip::new("Tip").build(window, cx))
                            .test_support(),
                    )
                    // A labelled kit Button keeps its tooltip as its description, disabled or
                    // not; an icon-only one is named by its tooltip instead.
                    .child(
                        Button::new("send")
                            .accessibility_id("send")
                            .label("Send")
                            .disabled(true)
                            .tooltip("Type a name first"),
                    )
                    .child(
                        Button::new("about")
                            .accessibility_id("about")
                            .icon(IconName::Info)
                            .tooltip("About"),
                    ),
            )
            .when(self.debounced, |this| {
                this.child(Button::new("late").label("Late"))
            })
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        Button::new("menu")
                            .label("Menu")
                            .dropdown_menu(|menu, _, _| {
                                menu.menu("Alpha", Box::new(Pick))
                                    .menu("Beta", Box::new(Pick))
                            }),
                    )
                    .child(div().w(px(140.)).child(Select::new(&self.env).id("env")))
                    // A spinner animates every frame while its layout stays still.
                    .child(Button::new("spin").label("Spin").on_click(cx.listener(
                        |view: &mut Self, _, _, cx| {
                            view.spinning = !view.spinning;
                            cx.notify();
                        },
                    )))
                    .when(self.spinning, |this| this.child(Spinner::new()))
                    .child(
                        Button::new("slow")
                            .label("Slow")
                            .on_click(cx.listener(|view: &mut Self, _, _, cx| view.slow(cx))),
                    )
                    // An occluding Dialog-role cover over a live button: a raw click lands
                    // on the cover, never on `covered`.
                    .child(
                        div()
                            .relative()
                            .child(
                                Button::new("covered")
                                    .label("Covered")
                                    .on_click(cx.listener(|view: &mut Self, _, _, cx| {
                                        view.covered_clicks += 1;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("cover")
                                    .role(Role::Dialog)
                                    .test_support()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .size_full()
                                    .occlude(),
                            ),
                    ),
            )
            .when(self.slow_done, |this| {
                this.child(Button::new("slow-done").label("Done"))
            })
            .when(self.booted, |this| {
                this.child(Button::new("booted").label("Booted"))
            })
            .when_some(self.greeting.clone(), |this, text| {
                this.child(Button::new("greeting").label(text))
            })
            // Last, so the fixtures above keep their positions.
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        Draggable(Button::new("chip").accessibility_id("chip"))
                            .on_drag(Chip, |_, _, _, cx| cx.new(|_| ChipGhost))
                            .0
                            .label("Chip"),
                    )
                    .child(
                        Button::new("dropzone")
                            .accessibility_id("dropzone")
                            .label(if self.dropped == 0 {
                                "Drop here".to_string()
                            } else {
                                format!("Dropped {}", self.dropped)
                            })
                            .on_drop(cx.listener(|view: &mut Self, _: &Chip, _, cx| {
                                view.dropped += 1;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("ask")
                            .accessibility_id("ask")
                            .label("Ask")
                            .on_click(
                                cx.listener(|view: &mut Self, _, window, cx| view.ask(window, cx)),
                            ),
                    )
                    // A drag source that reports itself disabled; last, so the others keep
                    // their positions.
                    .child(
                        AriaDisabled(
                            div()
                                .id("locked")
                                .role(Role::Button)
                                .on_drag(Chip, |_, _, _, cx| cx.new(|_| ChipGhost))
                                .child("Locked"),
                        )
                        .test_support(),
                    )
                    .child(
                        Button::new("zoom")
                            .accessibility_id("zoom")
                            .label(format!("Zoom {}", self.zoom)),
                    )
                    // An external file drop target, last so the others keep their positions;
                    // its label shows a drag over it, and the state line what it received.
                    .child(
                        Button::new("files")
                            .accessibility_id("files")
                            .label(match (&self.file_drops, self.file_hovering) {
                                (_, true) => "Files over".to_string(),
                                (Some(paths), false) => format!("Files: {}", paths.len()),
                                (None, false) => "Drop files".to_string(),
                            })
                            .on_drag_move(cx.listener(
                                |view: &mut Self, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                                    let over = event.bounds.contains(&event.event.position);
                                    if over && !view.file_hovering {
                                        view.file_over += 1;
                                    }
                                    if over != view.file_hovering {
                                        view.file_hovering = over;
                                        cx.notify();
                                    }
                                },
                            ))
                            .on_file_drop_exit(cx.listener(|view: &mut Self, _, _, cx| {
                                view.file_hovering = false;
                                view.file_exits += 1;
                                cx.notify();
                            }))
                            .on_drop(cx.listener(
                                |view: &mut Self, paths: &ExternalPaths, _, cx| {
                                    view.file_hovering = false;
                                    view.file_drops = Some(paths.paths().to_vec());
                                    cx.notify();
                                },
                            )),
                    )
                    // A width-dependent readout for `resize`, after the drop target so the
                    // others keep their positions.
                    .child(
                        Button::new("viewport")
                            .accessibility_id("viewport")
                            .label(format!("Viewport {}x{}", self.viewport.0, self.viewport.1)),
                    ),
            )
            // Only with `--secret`, so other trees and screenshots stay unchanged.
            .when(self.secret_form, |this| {
                this.child(Input::new(&self.secret).id("secret").mask_toggle())
            })
            // Only with `--dir` or `--fetch`, so other trees and screenshots stay unchanged.
            .when(self.listing.is_some() || self.fetch_url.is_some(), |this| {
                this.child(
                    h_flex()
                        .gap(px(8.))
                        .when_some(self.listing.clone(), |this, names| {
                            this.child(
                                Button::new("listing")
                                    .accessibility_id("listing")
                                    .label(format!("listing: {names}")),
                            )
                            .child(
                                Button::new("touch")
                                    .accessibility_id("touch")
                                    .label("Touch")
                                    .on_click(cx.listener(|view: &mut Self, _, _, _| {
                                        if let Some(dir) = &view.dir {
                                            std::fs::write(dir.join("touched"), "pilot-demo")
                                                .expect("write the touched file");
                                        }
                                    })),
                            )
                        })
                        .when(self.fetch_url.is_some(), |this| {
                            this.child(
                                Button::new("fetch")
                                    .accessibility_id("fetch")
                                    .label("Fetch")
                                    .on_click(
                                        cx.listener(|view: &mut Self, _, _, cx| view.fetch(cx)),
                                    ),
                            )
                        })
                        .when_some(self.fetched.clone(), |this, text| {
                            this.child(
                                Button::new("fetched")
                                    .accessibility_id("fetched")
                                    .label(text),
                            )
                        }),
                )
            })
            // Only with `--show-data`, so other trees and screenshots stay unchanged.
            .when_some(self.data_reused, |this, reused| {
                this.child(
                    Button::new("data")
                        .accessibility_id("data")
                        .label(if reused {
                            "data: reused"
                        } else {
                            "data: fresh"
                        }),
                )
            })
            // Only with `--show-appearance`, and only once a prompt failed, for the same reason.
            .when(self.show_appearance, |this| {
                let light = matches!(
                    window.appearance(),
                    WindowAppearance::Light | WindowAppearance::VibrantLight
                );
                this.child(
                    Button::new("appearance")
                        .accessibility_id("appearance")
                        .label(if light {
                            "Appearance light"
                        } else {
                            "Appearance dark"
                        }),
                )
            })
            .when_some(self.prompt_error.clone(), |this, error| {
                this.child(
                    Button::new("prompt-error")
                        .accessibility_id("prompt-error")
                        .label(format!("Prompt error: {error}")),
                )
            })
            // Only with `--late-paint-ms`, so other trees and screenshots stay unchanged.
            .when(self.late_paint.is_some(), |this| {
                this.child(
                    Button::new("repaint")
                        .accessibility_id("repaint")
                        .label(if self.repainting {
                            format!("Repaint {}...", self.repaints)
                        } else {
                            format!("Repaint {}", self.repaints)
                        })
                        .on_click(cx.listener(|view: &mut Self, _, _, cx| view.repaint(cx))),
                )
            })
            // Only with `--ticker-ms`, so other trees and screenshots stay unchanged.
            .when(self.ticker.is_some(), |this| {
                this.child(
                    Button::new("ticker")
                        .accessibility_id("ticker")
                        .label(self.ticker_label.clone())
                        .on_click(cx.listener(|view: &mut Self, _, _, cx| view.tick(cx))),
                )
                .when(
                    self.ticker_label == "Done" && self.ticker_heavy > 0,
                    |this| {
                        this.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .w(px(1200.))
                                .text_size(px(6.))
                                .children((0..self.ticker_heavy).map(|i| {
                                    div().child(format!("{:x}", i.wrapping_mul(2654435761)))
                                })),
                        )
                    },
                )
            })
            // Last, so the fixtures above keep their positions.
            .child(
                div()
                    .w(px(140.))
                    .child(Select::new(&self.plain).id("plain")),
            )
            // A disabled kit Checkbox: unlike the disabled `send` Button, its role lets AT-SPI
            // report it disabled. After `plain`, so the others keep their positions.
            .child(
                Checkbox::new("agree")
                    .accessibility_id("agree")
                    .label("Agree")
                    .disabled(true),
            )
            .into_any_element()
    }
}

impl DemoView {
    /// Appends `<keystroke>-<phase>` to the board's key log; Space also tracks `space_down`.
    fn log_key(&mut self, keystroke: &gpui_kit::Keystroke, phase: &str) {
        if keystroke.key == "space" {
            self.space_down = phase != "up";
        }
        let key = keystroke.unparse(OperatingSystem::Linux);
        self.key_log.push(format!("{key}-{phase}"));
    }

    pub fn shape(&self, id: &str) -> Option<&Shape> {
        self.shapes.iter().find(|s| s.id == id)
    }

    /// What window point `at` lands on: handles first, then shapes, each from the top of the
    /// push order down, so the app's hit test agrees with the host's rank.
    fn board_hit(&self, at: gpui_kit::Point<Pixels>) -> Option<BoardHit> {
        let origin = self.board_origin.get();
        let x = f32::from(at.x - origin.x) - self.pan.0;
        let y = f32::from(at.y - origin.y) - self.pan.1;
        let inside = |(rx, ry, rw, rh): (f32, f32, f32, f32)| {
            x >= rx && x < rx + rw && y >= ry && y < ry + rh
        };
        let handle = (0..self.shapes.len())
            .rev()
            .find(|&i| self.shapes[i].handle.is_some() && inside(self.shapes[i].handle_rect()));
        if let Some(i) = handle {
            return Some(BoardHit::Handle(i));
        }
        (0..self.shapes.len())
            .rev()
            .find(|&i| {
                let s = &self.shapes[i];
                inside((s.x, s.y, s.w, s.h))
            })
            .map(BoardHit::Shape)
    }

    /// A pan button above a canvas that publishes its shapes as synthetic accessibility leaves
    /// under the board's own node, as an app drawing on a GPUI canvas would.
    fn board_fixture(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (scale, mut pan) = (window.scale_factor(), self.pan);
        // Auto-pan sweeps 0..40 px and back every 2 s and asks for the next frame, so every
        // vblank moves every shape; the hit test ignores it, as no test clicks while panning.
        if let Some(start) = self.board_autopan {
            let t = start.elapsed().as_secs_f32() % 2.;
            let swing = 40. * (1. - (t - 1.).abs());
            pan = (pan.0 + swing, pan.1);
            window.request_animation_frame();
        }
        let (shapes, painted, origin) = (
            self.shapes.clone(),
            self.shapes.clone(),
            self.board_origin.clone(),
        );
        v_flex()
            .size_full()
            .p(px(16.))
            .gap(px(8.))
            // As on the default layout, record the modifiers each press and release carried.
            .capture_any_mouse_down(cx.listener(
                |view: &mut Self, event: &MouseDownEvent, _, cx| {
                    view.down_mods = modifier_names(event.modifiers);
                    view.up_mods.clear();
                    cx.notify();
                },
            ))
            .capture_any_mouse_up(cx.listener(|view: &mut Self, event: &MouseUpEvent, _, cx| {
                view.up_mods = modifier_names(event.modifiers);
                cx.notify();
            }))
            .child(Button::new("pan").label("Pan").on_click(cx.listener(
                |view: &mut Self, _, _, cx| {
                    if view.board_autopan_armed {
                        view.board_autopan.get_or_insert_with(Instant::now);
                    } else {
                        view.pan = (view.pan.0 + 30., view.pan.1 + 20.);
                    }
                    cx.notify();
                },
            )))
            .child(
                div()
                    .id("board")
                    .role(Role::Canvas)
                    .test_support()
                    .relative()
                    .when(self.board_clip, |board| board.overflow_hidden())
                    .w(px(600.))
                    .h(px(300.))
                    // Shapes are board-relative; the board's own node already holds its device
                    // bounds, so its corner anchors them. Push order is paint order, bottom first.
                    .a11y_synthetic_children(move |b| {
                        let (ox, oy) = b.parent_node().bounds().map_or((0., 0.), |r| (r.x0, r.y0));
                        let s = f64::from(scale);
                        let device = |(x, y, w, h): (f32, f32, f32, f32)| {
                            let (x, y) = (f64::from(x + pan.0), f64::from(y + pan.1));
                            accesskit::Rect {
                                x0: ox + x * s,
                                y0: oy + y * s,
                                x1: ox + (x + f64::from(w)) * s,
                                y1: oy + (y + f64::from(h)) * s,
                            }
                        };
                        for shape in &shapes {
                            let mut node = accesskit::Node::new(shape.role);
                            node.set_author_id(shape.id);
                            node.set_label(shape.label);
                            if let Some(description) = shape.description {
                                node.set_description(description);
                            }
                            node.set_selected(shape.selected);
                            node.set_bounds(device((shape.x, shape.y, shape.w, shape.h)));
                            let id = b.synthetic_node_id(shape.id);
                            b.push_child(id, node);
                        }
                        for shape in &shapes {
                            let Some(handle) = shape.handle else { continue };
                            let mut node = accesskit::Node::new(Role::Button);
                            node.set_author_id(handle);
                            node.set_label(format!("Resize {}", shape.label));
                            node.set_bounds(device(shape.handle_rect()));
                            let id = b.synthetic_node_id(handle);
                            b.push_child(id, node);
                        }
                    })
                    .track_focus(&self.board_focus)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|view: &mut Self, event: &MouseDownEvent, window, cx| {
                            // Any press focuses the board for its key log; an empty spot
                            // pressed while Space is down starts a pan.
                            view.board_focus.focus(window, cx);
                            match view.board_hit(event.position) {
                                Some(BoardHit::Handle(i)) => {
                                    let s = &view.shapes[i];
                                    view.resizing = Some((i, (s.w, s.h)));
                                }
                                Some(BoardHit::Shape(i)) => {
                                    view.shapes[i].selected = !view.shapes[i].selected
                                }
                                None if view.space_down => view.panning = Some(event.position),
                                None => {}
                            }
                            cx.notify();
                        }),
                    )
                    .on_mouse_move(
                        cx.listener(|view: &mut Self, event: &MouseMoveEvent, _, cx| {
                            if event.pressed_button.is_some() {
                                view.move_mods = Some(modifier_names(event.modifiers));
                                cx.notify();
                            }
                            if let Some(last) = view.panning
                                && event.pressed_button == Some(MouseButton::Left)
                            {
                                view.pan.0 += f32::from(event.position.x - last.x);
                                view.pan.1 += f32::from(event.position.y - last.y);
                                view.panning = Some(event.position);
                            }
                            let Some((i, _)) = view.resizing else { return };
                            view.moved = Some(match event.pressed_button {
                                Some(MouseButton::Left) => "left",
                                Some(MouseButton::Right) => "right",
                                Some(MouseButton::Middle) => "middle",
                                Some(MouseButton::Navigate(_)) => "navigate",
                                None => "none",
                            });
                            let (origin, pan) = (view.board_origin.get(), view.pan);
                            let shape = &mut view.shapes[i];
                            shape.w =
                                (f32::from(event.position.x - origin.x) - pan.0 - shape.x).max(20.);
                            shape.h =
                                (f32::from(event.position.y - origin.y) - pan.1 - shape.y).max(20.);
                            cx.notify();
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|view: &mut Self, _: &MouseUpEvent, _, cx| {
                            view.panning = None;
                            if view.resizing.take().is_some() {
                                view.resized += 1;
                                cx.notify();
                            }
                        }),
                    )
                    // Escape cancels a resize in flight, so the release that follows commits nothing.
                    .on_key_down(cx.listener(|view: &mut Self, event: &KeyDownEvent, _, cx| {
                        let phase = if event.is_held { "repeat" } else { "down" };
                        view.log_key(&event.keystroke, phase);
                        cx.notify();
                        if event.keystroke.key != "escape" {
                            return;
                        }
                        if let Some((i, (w, h))) = view.resizing.take() {
                            (view.shapes[i].w, view.shapes[i].h) = (w, h);
                            view.cancelled += 1;
                            cx.notify();
                        }
                    }))
                    .on_key_up(cx.listener(|view: &mut Self, event: &KeyUpEvent, _, cx| {
                        view.log_key(&event.keystroke, "up");
                        cx.notify();
                    }))
                    // The canvas fills the board, so its prepaint origin is the board's corner for
                    // the hit test; it paints shapes, then handles, in push order.
                    .child(
                        canvas(
                            move |bounds, _, _| origin.set(bounds.origin),
                            move |bounds, (), window, _| {
                                let rect = |(x, y, w, h): (f32, f32, f32, f32)| {
                                    Bounds::new(
                                        point(
                                            bounds.origin.x + px(x + pan.0),
                                            bounds.origin.y + px(y + pan.1),
                                        ),
                                        size(px(w), px(h)),
                                    )
                                };
                                for shape in &painted {
                                    let colour = if shape.selected {
                                        rgb(0x3b82f6)
                                    } else {
                                        rgb(0xcbd5e1)
                                    };
                                    window.paint_quad(fill(
                                        rect((shape.x, shape.y, shape.w, shape.h)),
                                        colour,
                                    ));
                                }
                                for shape in painted.iter().filter(|s| s.handle.is_some()) {
                                    window
                                        .paint_quad(fill(rect(shape.handle_rect()), rgb(0x0f172a)));
                                }
                            },
                        )
                        .size_full(),
                    ),
            )
    }
}

impl DemoView {
    /// The `--notes-bytes` layout. The seed is set once, as one value, so a megabyte costs
    /// one edit; its lines are 63 digits and a newline, to keep shaping cheap.
    fn notes_fixture(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(bytes) = self.notes_seed.take() {
            let text: String = (0..bytes)
                .map(|i| match i % 64 {
                    63 => '\n',
                    n => char::from(b'0' + (n % 10) as u8),
                })
                .collect();
            self.notes
                .update(cx, |notes, cx| notes.set_value(text, window, cx));
        }
        // The kit offers no masked or password-typed textarea, so the secret one
        // declares the password role instead.
        v_flex()
            .size_full()
            .child(
                div().id("notes").test_support().child(
                    Textarea::new(&self.notes)
                        .accessibility_id("notes")
                        .h(px(160.)),
                ),
            )
            .child(
                div().id("secret-notes").test_support().child(
                    Textarea::new(&self.secret_notes)
                        .accessibility_id("secret-notes")
                        .role(Role::PasswordInput)
                        .h(px(80.)),
                ),
            )
    }

    /// The `--a11y-rows` layout: rows with a role but no `.test_support()`, as an app's own
    /// list divs or a kit list that registers nothing, so the pilot lists them as synthetic rows.
    fn a11y_rows_fixture(&self) -> impl IntoElement {
        v_flex().size_full().p(px(8.)).child(
            div().id("ar-list").role(Role::List).w(px(160.)).children(
                ["red", "green", "blue"].into_iter().map(|name| {
                    div()
                        .id(gpui_kit::SharedString::from(format!("ar-{name}")))
                        .role(Role::ListItem)
                        .h(px(28.))
                        .child(name)
                }),
            ),
        )
    }

    /// The `--live-region` layout: a registered box around a kit LiveRegion, which registers no
    /// snapshot itself, and the buttons that change its text.
    fn live_region_fixture(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let set = |text: &'static str| {
            cx.listener(move |view: &mut Self, _, _, cx| {
                view.live_text = text.into();
                cx.notify();
            })
        };
        v_flex()
            .size_full()
            .p(px(8.))
            .child(
                div()
                    .id("live-box")
                    .test_support()
                    .role(Role::Group)
                    .w(px(240.))
                    .child(LiveRegion::new("live-status", self.live_text.clone()).h(px(28.))),
            )
            .child(
                Button::new("live-set")
                    .accessibility_id("live-set")
                    .label("Set")
                    .on_click(set("Saved 3 files")),
            )
            .child(
                Button::new("live-clear")
                    .accessibility_id("live-clear")
                    .label("Clear")
                    .on_click(set("")),
            )
    }

    /// The `--enter-form` layout: `line`, whose Enter presses are counted and move focus to
    /// `next`, and the count's probe.
    fn enter_fixture(&self) -> impl IntoElement {
        v_flex()
            .size_full()
            .child(
                Input::new(&self.enter_line)
                    .id("line")
                    .accessibility_id("line"),
            )
            .child(
                Input::new(&self.enter_next)
                    .id("next")
                    .accessibility_id("next"),
            )
            .child(
                Button::new("enter-probe")
                    .accessibility_id("enter-probe")
                    .label(format!("enters={}", self.enters)),
            )
            .child(
                div().id("chat").test_support().child(
                    Textarea::new(&self.enter_chat)
                        .accessibility_id("chat")
                        .h(px(80.)),
                ),
            )
            .child(
                Button::new("submit-probe")
                    .accessibility_id("submit-probe")
                    .label(format!("submits={}", self.submits)),
            )
    }

    /// The `--compose` layout: a textarea to compose into, a button that takes focus from it,
    /// and a probe labelled with what the fixture saw.
    fn compose_fixture(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .capture_key_down(cx.listener(|view: &mut Self, _: &KeyDownEvent, _, cx| {
                view.compose_keys += 1;
                cx.notify();
            }))
            .child(
                div().id("compose").test_support().child(
                    Textarea::new(&self.compose_text)
                        .accessibility_id("compose")
                        .h(px(120.)),
                ),
            )
            .child(
                div()
                    .capture_any_mouse_down(cx.listener(
                        |view: &mut Self, _: &MouseDownEvent, _, cx| {
                            view.compose_press = Some(view.compose_text.read(cx).is_composing());
                            cx.notify();
                        },
                    ))
                    .child(Button::new("compose-other").label("Elsewhere")),
            )
            .child(
                Button::new("compose-probe")
                    .accessibility_id("compose-probe")
                    .label(self.compose_line(cx)),
            )
    }

    /// The compose fixture's state as one line:
    /// `compose text=".." marked=.. keys=.. seen=.. press=..`.
    pub fn compose_line(&self, cx: &App) -> String {
        let state = self.compose_text.read(cx);
        let seen = match self.compose_seen {
            None => "none".to_string(),
            Some((active, mark)) => format!(
                "{}{}",
                if active { "active" } else { "inactive" },
                if mark { "+mark" } else { "" }
            ),
        };
        let press = match self.compose_press {
            None => "none",
            Some(true) => "mark",
            Some(false) => "clean",
        };
        format!(
            "compose text={:?} marked={} keys={} seen={seen} press={press}",
            state.value().as_ref(),
            state.is_composing(),
            self.compose_keys,
        )
    }

    /// A click-opened kit popover whose content (a button and an observed div) is drawn over
    /// the observed `under-*` rows laid out below its trigger.
    fn popover_fixture(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let under = |ix: usize, cx: &mut Context<Self>| {
            Button::new(("under", ix))
                .label(format!("Under {ix}"))
                .w(px(240.))
                .on_click(cx.listener(|view: &mut Self, _, _, cx| {
                    view.under_clicks += 1;
                    cx.notify();
                }))
        };
        // As Apinata's collection switcher: a click-opened popover in the kit's title bar,
        // behind an `overflow_hidden` row, over rows nested deeper than its content.
        let popover = Popover::new("pop")
            .trigger(Button::new("pop-trigger").label("Pop"))
            .content(move |_, _, _| {
                let view = view.clone();
                v_flex()
                    .w(px(200.))
                    .child(
                        Button::new("pop-item")
                            .label("Item")
                            .on_click(move |_, _, cx| {
                                view.update(cx, |v, cx| {
                                    v.pop_clicks += 1;
                                    cx.notify();
                                })
                            }),
                    )
                    .child(div().id("pop-mark").test_support().h(px(40.)).w_full())
            });
        let deep = (1..=12usize).fold(
            v_flex()
                .gap(px(4.))
                .child(under(1, cx))
                .child(under(2, cx))
                .child(under(3, cx))
                .into_any_element(),
            |inner, level| div().id(("nest", level)).child(inner).into_any_element(),
        );
        v_flex()
            .size_full()
            .child(
                TitleBar::new().child(
                    h_flex()
                        .id("title-row")
                        .test_support()
                        .absolute()
                        .inset_0()
                        .child(h_flex().min_w_0().overflow_hidden().child(popover)),
                ),
            )
            .child(div().p(px(8.)).child(deep))
    }
}

impl DemoView {
    /// Two kit dialogs stacked in the window's dialog layer, as tf2tools' detail view opens a
    /// second dialog over its own: A's body scrolls under a kit scrollbar covering the body.
    fn stacked_dialogs_fixture(&self, how: OpenB, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let open_b = move |window: &mut Window, cx: &mut App| {
            let view = view.clone();
            window.open_dialog(cx, move |dialog, _, _| {
                let view = view.clone();
                dialog.title("Dialog B").w(px(240.)).child(
                    Button::new("dlg-b-mark")
                        .label("Mark")
                        .on_click(move |_, _, cx| {
                            view.update(cx, |v, cx| {
                                v.dlg_b_clicks += 1;
                                cx.notify();
                            })
                        }),
                )
            });
        };
        let open_a = move |window: &mut Window, cx: &mut App| {
            let open_b = open_b.clone();
            window.open_dialog(cx, move |dialog, _, _| {
                let open_b = open_b.clone();
                let rows = (0..60).map(|i| div().h(px(24.)).child(format!("Detail {i}")));
                dialog
                    .title("Dialog A")
                    .w(px(560.))
                    .child(Button::new("dlg-open-b").label("Open B").on_click(
                        move |_, window, cx| {
                            if how == OpenB::Deferred {
                                let open_b = open_b.clone();
                                window.defer(cx, move |window, cx| open_b(window, cx));
                            } else {
                                open_b(window, cx);
                            }
                        },
                    ))
                    .child(
                        v_flex()
                            .id("dlg-body")
                            .h(px(260.))
                            .children(rows)
                            .overflow_y_scrollbar(),
                    )
            });
        };
        v_flex().size_full().p(px(8.)).child(
            Button::new("dlg-open-a")
                .label("Open A")
                .on_click(move |_, window, cx| open_a(window, cx)),
        )
    }

    /// A kit Dialog holding a plain-string Select: the Select's rows are drawn over the
    /// dialog although their popup is deferred outside it.
    fn select_in_dialog_fixture(&self) -> impl IntoElement {
        let state = self.dialog_select.clone();
        v_flex()
            .size_full()
            .p(px(8.))
            .child(
                Button::new("sid-open")
                    .label("Open")
                    .on_click(move |_, window, cx| {
                        let state = state.clone();
                        window.open_dialog(cx, move |dialog, _, _| {
                            dialog.title("Pick").w(px(320.)).child(
                                div()
                                    .w(px(140.))
                                    .child(Select::new(&state).id("sid-select")),
                            )
                        });
                    }),
            )
    }

    /// A focused `ctx-focus` group before a `ctx-target` with a right-click kit context menu.
    /// The group (it needs a role to own an accessibility node) reports focus in prepaint
    /// before the menu takes focus, so both report it on the frame the menu opens.
    fn context_menu_fixture(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if std::mem::take(&mut self.focus_ctx_pending) {
            self.ctx_focus.focus(window, cx);
        }
        let view = cx.entity();
        v_flex()
            .size_full()
            .p(px(8.))
            .gap(px(8.))
            .child(
                div()
                    .id("ctx-focus")
                    .test_support()
                    .role(Role::Group)
                    .track_focus(&self.ctx_focus)
                    .w(px(240.))
                    .h(px(40.))
                    .child("Focused"),
            )
            .child(
                div()
                    .id("ctx-target")
                    .test_support()
                    .w(px(240.))
                    .h(px(120.))
                    .child("Right-click me")
                    .context_menu(move |menu, _, _| {
                        let view = view.clone();
                        menu.item(PopupMenuItem::new("Rename").on_click(move |_, _, cx| {
                            view.update(cx, |v, cx| {
                                v.ctx_clicks += 1;
                                cx.notify();
                            })
                        }))
                    }),
            )
    }
}

/// Writes its path when dropped. Held in a main-thread local, it is dropped only by libc's
/// `exit`, which runs thread-local destructors before the atexit handlers.
struct ExitMarker(PathBuf);

impl Drop for ExitMarker {
    fn drop(&mut self) {
        std::fs::write(&self.0, b"exit ran destructors\n").ok();
    }
}

thread_local! {
    static EXIT_MARKER: std::cell::RefCell<Option<ExitMarker>> = const { std::cell::RefCell::new(None) };
}

fn arm_exit_marker(path: PathBuf) {
    EXIT_MARKER.with(|marker| *marker.borrow_mut() = Some(ExitMarker(path)));
}

/// pilot-demo's opt-in: the kit's assets, the kit's init, and the demo window.
pub struct Demo;

impl gpui_pilot_host::PilotApp for Demo {
    fn assets(&self) -> Option<std::sync::Arc<dyn gpui_kit::AssetSource>> {
        Some(std::sync::Arc::new(gpui_kit::assets::AllAssets))
    }

    fn init(&self, cx: &mut App) {
        init(cx);
    }

    /// Opens the demo, greets with `PILOT_DEMO_GREETING` when set, boots on `--boot`, keeps
    /// its count in the launch's data dir on `--persist`, and guards its close on
    /// `--guard-close`, applies `--dir`, `--fetch`, `--render-delay-ms` and `--late-paint-ms`,
    /// shows data reuse on `--show-data` and the appearance on `--show-appearance`, shows only
    /// the long list on `--list`, only the popover fixture on `--popover`, only the context menu
    /// fixture on `--context-menu`, only the compose fixture on `--compose`, and the canvas
    /// fixture on `--board`. `--fail-open` fails the open without a window, and `--open-closed`
    /// removes the window before resolving to its stale handle; `--open-delay-ms <n>` waits
    /// `n` ms before opening. `--exit-marker <path>` writes `path` from an exit-time
    /// destructor, which shows whether the host's exit ran them.
    fn open(
        &self,
        launch: gpui_pilot_host::Launch,
        cx: &mut App,
    ) -> Task<anyhow::Result<AnyWindowHandle>> {
        if let Some(pair) = launch
            .args
            .windows(2)
            .find(|pair| pair[0] == "--exit-marker")
        {
            arm_exit_marker(PathBuf::from(&pair[1]));
        }
        if launch.args.iter().any(|arg| arg == "--fail-open") {
            return Task::ready(Err(anyhow::anyhow!(
                "pilot-demo: open failed as --fail-open asked"
            )));
        }
        let open_closed = launch.args.iter().any(|arg| arg == "--open-closed");
        let open_delay = launch
            .args
            .windows(2)
            .find(|pair| pair[0] == "--open-delay-ms")
            .and_then(|pair| pair[1].parse::<u64>().ok());
        let greeting = std::env::var("PILOT_DEMO_GREETING").ok();
        cx.spawn(async move |cx| {
            if let Some(ms) = open_delay {
                cx.background_executor()
                    .timer(Duration::from_millis(ms))
                    .await;
            }
            if open_closed {
                // Removing the last window would otherwise quit the app before its Hello.
                cx.update(|cx| cx.set_quit_mode(QuitMode::Explicit));
            }
            let (handle, demo) = cx.update(open).await?;
            cx.update(|cx| {
                if launch.args.iter().any(|arg| arg == "--guard-close") {
                    handle.update(cx, |_, window, cx| guard_close(demo.clone(), window, cx))?;
                }
                let boot = launch.args.iter().any(|arg| arg == "--boot");
                let persist = launch.args.iter().any(|arg| arg == "--persist");
                let show_data = launch.args.iter().any(|arg| arg == "--show-data");
                let show_appearance = launch.args.iter().any(|arg| arg == "--show-appearance");
                demo.update(cx, |view, cx| {
                    view.greeting = greeting;
                    view.data_reused = show_data.then_some(launch.reused);
                    view.show_appearance = show_appearance;
                    view.configure(&launch.args);
                    if persist {
                        view.persist_to(launch.data_dir.join("clicks"));
                    }
                    if boot {
                        view.boot(cx);
                    }
                    cx.notify();
                });
                anyhow::Ok(())
            })?;
            if open_closed {
                // GPUI drops a removed window at the end of this same `update_window`.
                cx.update(|cx| handle.update(cx, |_, window, _| window.remove_window()))?;
            }
            Ok(handle.into())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{QuadFill, Quads, SlowPhase, parse_quads, parse_slow_phase};

    #[test]
    fn slow_phase_reads_a_phase_and_milliseconds() {
        let ms = Duration::from_millis;
        assert_eq!(
            parse_slow_phase("render:25"),
            Some((SlowPhase::Render, ms(25)))
        );
        assert_eq!(
            parse_slow_phase("prepaint:5"),
            Some((SlowPhase::Prepaint, ms(5)))
        );
        assert_eq!(parse_slow_phase("paint:0"), Some((SlowPhase::Paint, ms(0))));
        for bad in ["layout:5", "paint", "paint:", "paint:x", ":5", ""] {
            assert_eq!(parse_slow_phase(bad), None, "{bad}");
        }
    }

    #[test]
    fn quads_reads_a_fill_and_a_count() {
        assert_eq!(
            parse_quads("opaque:100"),
            Some(Quads {
                fill: QuadFill::Opaque,
                count: 100
            })
        );
        assert_eq!(
            parse_quads("translucent:0"),
            Some(Quads {
                fill: QuadFill::Translucent,
                count: 0
            })
        );
        for bad in ["solid:4", "opaque", "opaque:", "opaque:-1", ":4", ""] {
            assert_eq!(parse_quads(bad), None, "{bad}");
        }
    }
}

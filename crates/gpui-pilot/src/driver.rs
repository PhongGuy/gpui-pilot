//! The `Driver`: one app at a time through launch, requests, screenshots, crashes and close.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

use gpui_pilot_protocol::{
    A11Y_FRAMES_VERSION, Answered, Appearance, COMPOSE_VERSION, ComposeEnd, DEFAULT_REFRESH_HZ,
    DRAG_BUTTON_VERSION, DROP_VERSION, ErrorCode, HOLD_VERSION, KEY_HOLD_VERSION, LaunchParams,
    MODIFIERS_VERSION, MouseButton, Outcome, PICK_FAIL_VERSION, PROTOCOL_VERSION, PickAnswer,
    PilotError, REFRESH_RATES_HZ, RESIZE_MAX, RESIZE_MIN, RESIZE_VERSION, Reply, Request, Target,
    redacted,
};
use gpui_pilot_session::SessionError;
use gpui_pilot_session::sandbox;
use serde_json::{Value, json};

use crate::backend::BackendError;
use crate::bound::cut;
use crate::config::{BindFrom, Checked, Config, Mode, arg_binds, pin_bind};
use crate::error::ToolError;
use crate::launch::{
    Host, LaunchDir, Timeouts, app_env, exe_was_replaced, log_tail, private_file, read_span,
    run_build, session_command, spawn_host, start_host, with_in_the_way,
};
use crate::params::{
    CloseArgs, ComposeArgs, LaunchArgs, Network, ScreenshotArgs, TypeArgs, absolute, structured,
};
use crate::redact::{scrub_error, typed_result};
use crate::stage::Stage;

/// Added to a request's own budget before the server gives up on its reply.
pub(crate) const REPLY_MARGIN: Duration = Duration::from_secs(30);
/// The longest launch settle; with the host's startup it stays inside the hello timeout.
const MAX_LAUNCH_SETTLE_MS: u64 = 20_000;
/// The display scales `launch` accepts.
const LAUNCH_SCALE: std::ops::RangeInclusive<f32> = 0.5..=4.0;
/// The longest window side `launch` accepts in device pixels, the headless render target limit.
const MAX_DEVICE_SIDE: f32 = 8192.0;
/// How long a host whose socket closed gets to report its exit status.
const CRASH_WAIT: Duration = Duration::from_secs(2);
/// Characters a `type` sends per request. Every key can cost the app a frame, so each
/// chunk gets its own reply deadline and the app draws between chunks.
const TYPE_CHUNK_CHARS: usize = 40;
/// A screenshot's own budget; `REPLY_MARGIN` comes on top.
const SCREENSHOT_BUDGET: Duration = Duration::from_secs(2);
/// Added to the hello timeout in session mode, so a slow KWin (5 s), window (15 s) or tree
/// stage (15 s plus one unanswered 2 s accessibility call) reports its own name, not `stage hello`.
const SESSION_HELLO_EXTRA: Duration = Duration::from_secs(35);
/// How long `close` waits for the `Closed` reply.
const CLOSE_LIMIT: Duration = Duration::from_secs(5);
/// How long `close` waits for the exit before the group is killed.
const EXIT_WAIT: Duration = Duration::from_secs(10);

pub(crate) struct Driver {
    root: PathBuf,
    temp: PathBuf,
    timeouts: Timeouts,
    /// The PATH the session preflight searches for its host tools.
    tool_path: OsString,
    running: Option<Running>,
    /// The closed app's launch dir, parked by `close` with `keep_data` for the next launch.
    kept: Option<Kept>,
    /// Every text `type` redacted (or sent in a call that failed), scrubbed from later replies
    /// until the next `launch`, since an app may echo it (a plain input's value in `tree`).
    secrets: Vec<String>,
    /// Runs between a session launch's first arg check and closing the old app.
    #[cfg(test)]
    after_arg_check: Option<Box<dyn FnMut() + Send>>,
}

/// Fields drop in declaration order: the host's process group is killed and reaped before
/// its launch directory is removed.
struct Running {
    host: Host,
    dir: LaunchDir,
    shots: u32,
    /// Maps session pick paths; `None` for a headless app, which answers with host paths.
    stage: Option<Stage>,
    mode: Mode,
    /// The folder this app was configured, built and launched from.
    project: PathBuf,
}

/// A closed app's launch dir (and pick dirs), parked for a `keep_data` launch. Removed when
/// replaced, when a launch without `keep_data` starts, and when the driver drops.
struct Kept {
    dir: LaunchDir,
    mode: Mode,
    stage: Option<Stage>,
    /// The kept app's project folder; data is reused only by a launch from the same one.
    project: PathBuf,
}

/// The request a pick sends, and the paths the app is given. Headless (`stage` None): the
/// timeout is removed, so a protocol 2 host sees its old frame, and no paths are reported.
/// Session: `Paths` mapped through `stage.map`; `Cancel` and the timeout pass unchanged.
pub(crate) fn pick_request(
    request: Request,
    stage: Option<&mut Stage>,
) -> Result<(Request, Option<Vec<PathBuf>>), ToolError> {
    let Request::PickFile {
        answer,
        settle_ms,
        timeout_ms,
    } = request
    else {
        return Ok((request, None));
    };
    let Some(stage) = stage else {
        let sent = Request::PickFile {
            answer,
            settle_ms,
            timeout_ms: None,
        };
        return Ok((sent, None));
    };
    let (answer, paths) = match answer {
        PickAnswer::Paths(paths) => {
            let mapped = stage.map(&paths)?;
            (PickAnswer::Paths(mapped.clone()), Some(mapped))
        }
        other => (other, None),
    };
    let sent = Request::PickFile {
        answer,
        settle_ms,
        timeout_ms,
    };
    Ok((sent, paths))
}

/// The launch's refresh rate: the launch argument, then the mode's config, then the default.
fn refresh_hz(launch: Option<u32>, config: Option<u32>) -> u32 {
    launch.or(config).unwrap_or(DEFAULT_REFRESH_HZ)
}

/// Refuses a session output whose device width libxcvt would silently change at its rate,
/// naming the nearest logical widths it keeps.
fn check_output(output: &sandbox::Output) -> Result<(), ToolError> {
    let Err(refused) = output.check_custom_mode() else {
        return Ok(());
    };
    let width = |w: Option<u32>| w.map_or_else(|| "none".to_owned(), |w| w.to_string());
    Err(ToolError::new(
        ErrorCode::InvalidArgument,
        format!(
            "at {} Hz libxcvt would turn the device width {} into {}; the nearest logical widths \
             it keeps at scale {} are {} below and {} above, and `refresh_hz: 60` accepts any width",
            output.refresh_hz,
            refused.device_width,
            refused.cvt_width,
            output.scale,
            width(refused.below),
            width(refused.above),
        ),
    )
    .with("field", "width"))
}

/// Fails the launch when the session output advertises a rate other than the derived one,
/// which is how KWin reports a custom mode it fell back from.
fn check_refresh(expected_mhz: u32, advertised_mhz: u32) -> Result<(), ToolError> {
    if expected_mhz == advertised_mhz {
        return Ok(());
    }
    Err(ToolError::new(
        ErrorCode::LaunchFailed,
        format!(
            "the session output runs at {advertised_mhz} mHz, not the derived {expected_mhz} mHz"
        ),
    ))
}

/// The sandbox's view of a session network; `host` never reaches a sandbox.
fn sandbox_network(network: Network) -> sandbox::Network {
    match network {
        Network::Pasta => sandbox::Network::Pasta,
        _ => sandbox::Network::None,
    }
}

/// Checks the host tools a session on `network` needs, searching `tool_path`.
fn preflight(tool_path: &OsStr, network: Network) -> Result<(), ToolError> {
    sandbox::preflight_in(tool_path, sandbox_network(network)).map_err(|error| match error {
        SessionError::EnvironmentMissing { ref tool, .. } => {
            let tool = tool.clone();
            ToolError::new(ErrorCode::EnvironmentMissing, error.to_string()).with("tool", tool)
        }
        other => ToolError::from(PilotError::from(other)),
    })
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Headless => "headless",
        Mode::Session => "session",
    }
}

fn not_running() -> ToolError {
    ToolError::new(
        ErrorCode::NotRunning,
        "no app is running; call launch first",
    )
}

/// The refusal a v0.14.0 or v0.14.1 host gives a `compose` deactivate with nothing composing.
const OLD_IDLE_DEACTIVATE: &str = "nothing is composing; start one with text";

/// Rewrites an older host's refusal of an idle `compose` deactivate to name the host that
/// allows it. Both hosts speak protocol 16, so no version gate can tell them apart.
fn name_idle_deactivate_host(request: &Request, error: ToolError) -> ToolError {
    let idle_deactivate = matches!(
        request,
        Request::Compose {
            text: None,
            end: Some(ComposeEnd::Deactivate),
            ..
        }
    );
    if idle_deactivate
        && error.error.code == ErrorCode::InvalidArgument
        && error.error.message == OLD_IDLE_DEACTIVATE
    {
        return ToolError::new(
            ErrorCode::Unsupported,
            "compose deactivate with nothing composing needs a host built from v0.14.2 or later",
        );
    }
    error
}

/// Refuses, before anything reaches the host, a request that uses a field the host's protocol
/// predates: `modifiers` on `click` and `drag` need a protocol 8 host, and a non-left `button`
/// on `drag` a protocol 9 one, `drop` a protocol 10 one, `resize` a protocol 11 one, `a11y`
/// on `frames` a protocol 12 one, `fail` on `pick_file` a protocol 13 one, a held or
/// continued drag a protocol 14 one, a held or released `key` a protocol 15 one and `compose`
/// a protocol 16 one; an older host would close the connection on them or refuse them as
/// unreadable.
fn refuse_unsupported(request: &Request, host_version: u32) -> Result<(), ToolError> {
    if matches!(
        request,
        Request::PickFile {
            answer: PickAnswer::Fail(_),
            ..
        }
    ) && host_version < PICK_FAIL_VERSION
    {
        return Err(ToolError::new(
            ErrorCode::Unsupported,
            format!(
                "`fail` on pick_file needs a host built from v0.10.0 or later; \
                 this host speaks protocol {host_version}"
            ),
        ));
    }
    if matches!(request, Request::Compose { .. }) && host_version < COMPOSE_VERSION {
        return Err(ToolError::new(
            ErrorCode::Unsupported,
            format!(
                "compose needs a host built from v0.14.0 or later; \
                 this host speaks protocol {host_version}"
            ),
        ));
    }
    if matches!(request, Request::Key { phase: Some(_), .. }) && host_version < KEY_HOLD_VERSION {
        return Err(ToolError::new(
            ErrorCode::Unsupported,
            format!(
                "held keys need a host built from v0.13.0 or later; \
                 this host speaks protocol {host_version}"
            ),
        ));
    }
    if matches!(
        request,
        Request::Drag { hold: true, .. } | Request::DragOn { .. }
    ) && host_version < HOLD_VERSION
    {
        return Err(ToolError::new(
            ErrorCode::Unsupported,
            format!(
                "a held or continued drag needs a host built from v0.12.0 or later; \
                 this host speaks protocol {host_version}"
            ),
        ));
    }
    if matches!(request, Request::FramesStart { a11y: true, .. })
        && host_version < A11Y_FRAMES_VERSION
    {
        return Err(ToolError::new(
            ErrorCode::Unsupported,
            format!(
                "`a11y` on frames needs a host built from v0.9.0 or later; \
                 this host speaks protocol {host_version}"
            ),
        ));
    }
    if matches!(request, Request::Resize { .. }) && host_version < RESIZE_VERSION {
        return Err(ToolError::new(
            ErrorCode::Unsupported,
            format!(
                "resize needs a host built from kit-0.7.1-p18 or later; \
                 this host speaks protocol {host_version}"
            ),
        ));
    }
    if matches!(request, Request::Drop { .. }) && host_version < DROP_VERSION {
        return Err(ToolError::new(
            ErrorCode::Unsupported,
            format!(
                "drop needs a host built from kit-0.7.1-p17 or later; \
                 this host speaks protocol {host_version}"
            ),
        ));
    }
    if let Request::Drag { button, .. } = request
        && *button != MouseButton::Left
        && host_version < DRAG_BUTTON_VERSION
    {
        return Err(ToolError::new(
            ErrorCode::Unsupported,
            format!(
                "`button` on drag needs a host built from kit-0.7.1-p15 or later; \
                 this host speaks protocol {host_version}"
            ),
        ));
    }
    let (Request::Click { modifiers, .. } | Request::Drag { modifiers, .. }) = request else {
        return Ok(());
    };
    if modifiers.is_empty() || host_version >= MODIFIERS_VERSION {
        return Ok(());
    }
    Err(ToolError::new(
        ErrorCode::Unsupported,
        format!(
            "modifiers on click and drag need a host built from kit-0.7.1-p12 or later; \
             this host speaks protocol {host_version}"
        ),
    ))
}

/// A backend call's outcome as a reply or a tool error; a closed connection is the caller's
/// to interpret.
fn reply_of(outcome: Result<Outcome, BackendError>, limit: Duration) -> Result<Reply, ToolError> {
    match outcome {
        Ok(Outcome::Ok(reply)) => Ok(reply),
        Ok(Outcome::Err(error)) => Err(error.into()),
        Ok(other) => Err(ToolError::new(
            ErrorCode::Internal,
            format!("unexpected outcome {other:?}"),
        )),
        Err(BackendError::Closed) => Err(ToolError::new(
            ErrorCode::AppCrashed,
            "the app closed its connection",
        )),
        Err(BackendError::Timeout) => Err(ToolError::new(
            ErrorCode::Timeout,
            format!("no reply from the app within {limit:?}; it is still running"),
        )),
        Err(BackendError::Malformed(why)) => Err(ToolError::new(
            ErrorCode::Internal,
            format!("malformed reply from the app: {why}"),
        )),
        Err(BackendError::Stalled(why)) => Err(ToolError::new(
            ErrorCode::Timeout,
            format!("{why}, so the connection to the app was closed; launch it again"),
        )),
    }
}

/// `error` with the count of characters known typed, in its message and a `typed` field. The
/// count is a lower bound: the chunk that failed may be partly typed.
fn typed_progress(mut error: ToolError, typed: usize, total: usize) -> ToolError {
    error.error.message = format!(
        "{} (at least {typed} of {total} characters were typed; the chunk that failed may be partly typed)",
        error.error.message
    );
    error.with("typed", typed)
}

/// One piece of a chunked `type`: its text and the timeout and settle it carries.
#[derive(Debug, PartialEq)]
struct TypePiece {
    text: String,
    timeout_ms: u64,
    settle_ms: u64,
}

/// Splits `text` into `TYPE_CHUNK_CHARS` pieces on `char` boundaries, which is how the host
/// types (one keystroke per `char`), so no piece separates anything the host keeps together.
/// A CRLF is never cut, since the session types it as one Return: a piece ending on its `\r`
/// takes the `\n` too. The focusing timeout rides the first piece and the settle only the last.
fn type_pieces(text: &str, timeout_ms: u64, settle_ms: u64) -> Vec<TypePiece> {
    let chars: Vec<char> = text.chars().collect();
    let mut cuts = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let mut end = (start + TYPE_CHUNK_CHARS).min(chars.len());
        if chars[end - 1] == '\r' && chars.get(end) == Some(&'\n') {
            end += 1;
        }
        cuts.push(start..end);
        start = end;
    }
    let count = cuts.len();
    cuts.into_iter()
        .enumerate()
        .map(|(i, cut)| TypePiece {
            text: chars[cut].iter().collect(),
            timeout_ms: if i == 0 { timeout_ms } else { 0 },
            settle_ms: if i + 1 == count { settle_ms } else { 0 },
        })
        .collect()
}

/// What one step of a headless `type` with line breaks sends: text, or Enter presses.
#[derive(Debug, PartialEq)]
enum Stroke {
    Text(String),
    Enter(usize),
}

/// One step of a headless `type` with line breaks, with the bytes of the text it covers.
#[derive(Debug, PartialEq)]
struct TypeStep {
    stroke: Stroke,
    span: std::ops::Range<usize>,
    timeout_ms: u64,
    settle_ms: u64,
}

/// Plans a headless `type`: the text between line breaks as `type_pieces`, each run of breaks
/// as Enter presses (a CRLF is one), at most `TYPE_CHUNK_CHARS` per step for the same reason.
/// A leading break gets an empty text step first, so the focusing click and the host's
/// refusals come before any Enter. The timeout rides the first step and the settle the last.
fn type_steps(text: &str, timeout_ms: u64, settle_ms: u64) -> Vec<TypeStep> {
    let bytes = text.as_bytes();
    let is_break = |at: usize| matches!(bytes.get(at), Some(b'\n' | b'\r'));
    let step = |stroke, span| TypeStep {
        stroke,
        span,
        timeout_ms: 0,
        settle_ms: 0,
    };
    let mut steps = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let start = at;
        if is_break(at) {
            let mut presses = 0;
            let mut run = at;
            while is_break(at) {
                at += if bytes[at..].starts_with(b"\r\n") {
                    2
                } else {
                    1
                };
                presses += 1;
                if presses == TYPE_CHUNK_CHARS || !is_break(at) {
                    steps.push(step(Stroke::Enter(presses), run..at));
                    (presses, run) = (0, at);
                }
            }
        } else {
            // Breaks are ASCII, so stopping on one never cuts a character.
            while at < bytes.len() && !is_break(at) {
                at += 1;
            }
            let mut from = start;
            for piece in type_pieces(&text[start..at], 0, 0) {
                let to = from + piece.text.len();
                steps.push(step(Stroke::Text(piece.text), from..to));
                from = to;
            }
        }
    }
    if matches!(
        steps.first(),
        Some(TypeStep {
            stroke: Stroke::Enter(_),
            ..
        })
    ) {
        steps.insert(0, step(Stroke::Text(String::new()), 0..0));
    }
    if let Some(first) = steps.first_mut() {
        first.timeout_ms = timeout_ms;
    }
    if let Some(last) = steps.last_mut() {
        last.settle_ms = settle_ms;
    }
    steps
}

/// The forms of a typed `text` an app could hold: the text itself, and with a line break,
/// each line, the lines joined (a single-line input drops the breaks) and the text with every
/// break as LF (a textarea's form).
fn secret_forms(text: &str) -> Vec<String> {
    let mut forms = vec![text.to_owned()];
    if text.contains(['\n', '\r']) {
        let lines: Vec<&str> = text.split(['\n', '\r']).filter(|l| !l.is_empty()).collect();
        let joined = lines.concat();
        let lf = text.replace("\r\n", "\n").replace('\r', "\n");
        for form in lines.into_iter().map(str::to_owned).chain([joined, lf]) {
            if !form.is_empty() && !forms.contains(&form) {
                forms.push(form);
            }
        }
    }
    forms
}

/// Polls `child` until it exits or `limit` passes; `None` when it is still running.
fn wait_for_exit(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => return None,
        }
    }
}

/// The config's binds then the launch args' binds, each pinned to the inode it names now.
/// `LaunchFailed` naming the bind (or the arg, with field `args`) when one is now refused.
fn session_binds(config: &[String], args: &[String]) -> Result<Vec<Checked>, ToolError> {
    let failed = |why: String| ToolError::new(ErrorCode::LaunchFailed, why);
    let mut binds = config
        .iter()
        .map(|spec| {
            pin_bind(spec, BindFrom::Config).map_err(|why| failed(format!("bind {spec}: {why}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    binds.extend(arg_binds(args).map_err(|why| failed(why).with("field", "args"))?);
    Ok(binds)
}

impl Driver {
    /// `root` holds `gpui-pilot.toml`; launch directories go under `temp`.
    pub fn new(root: PathBuf, temp: PathBuf, timeouts: Timeouts) -> Driver {
        Driver {
            root,
            temp,
            timeouts,
            tool_path: sandbox::SANDBOX_PATH.into(),
            running: None,
            kept: None,
            secrets: Vec::new(),
            #[cfg(test)]
            after_arg_check: None,
        }
    }

    /// The PATH `preflight` searches. `Driver::new` sets `tool_path` to the sandbox's own
    /// `PATH`; only tests replace it.
    #[cfg(test)]
    pub fn with_tool_path(self, path: OsString) -> Driver {
        Driver {
            tool_path: path,
            ..self
        }
    }

    /// The folder relative tool paths resolve against: the running app's project folder, else
    /// the server root.
    pub fn base(&self) -> &Path {
        self.running.as_ref().map_or(&self.root, |r| &r.project)
    }

    /// `{ mode, network, pid, host_pid, window: { w, h, scale }, data_dir, reused, build_ms,
    /// start_ms, refresh_hz, settled }`; `refresh_hz` is the rate the display really runs at,
    /// `host_pid` the app's pid in the server's pid namespace, absent when it cannot be found.
    pub fn launch(&mut self, args: LaunchArgs) -> Result<Value, ToolError> {
        // Bad arguments fail before anything touches the running app or the config.
        if args.settle_ms > MAX_LAUNCH_SETTLE_MS {
            return Err(ToolError::new(
                ErrorCode::InvalidArgument,
                format!("`settle_ms` is at most {MAX_LAUNCH_SETTLE_MS}"),
            ));
        }
        // The backends size outputs, CVT modes and node bounds from these, so only sane ones pass.
        for (field, side) in [("width", args.width), ("height", args.height)] {
            if !(RESIZE_MIN..=RESIZE_MAX).contains(&side) {
                return Err(ToolError::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "`{field}` is logical pixels between {RESIZE_MIN} and {RESIZE_MAX}, not {side}"
                    ),
                )
                .with("field", field));
            }
        }
        // As `resize` refuses headless, since a side past the render target breaks every frame.
        let device_side = args.width.max(args.height) * args.scale;
        if !LAUNCH_SCALE.contains(&args.scale) || device_side > MAX_DEVICE_SIDE {
            return Err(ToolError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "`scale` is between {} and {} and keeps each side within {MAX_DEVICE_SIDE} \
                     device pixels; {}x{} at scale {} does not",
                    LAUNCH_SCALE.start(),
                    LAUNCH_SCALE.end(),
                    args.width,
                    args.height,
                    args.scale
                ),
            )
            .with("field", "scale"));
        }
        // The backends derive periods and CVT modes from the rate, so only measured rates pass.
        if let Some(hz) = args.refresh_hz
            && !REFRESH_RATES_HZ.contains(&hz)
        {
            return Err(ToolError::new(
                ErrorCode::InvalidArgument,
                format!("`refresh_hz` must be one of {REFRESH_RATES_HZ:?}, not {hz}"),
            )
            .with("field", "refresh_hz"));
        }
        let env = app_env(&args.env)?;
        // The folder that supplies config, build, binary and binds for this launch. Its path is
        // re-read at use; whoever could swap a parent folder in between could edit the config.
        let project = match &args.project_dir {
            Some(dir) => crate::project::resolve(&self.root, dir)?,
            None => self.root.clone(),
        };
        // A host that exited on its own is forgotten, so it never reports AlreadyRunning.
        if let Some(running) = &mut self.running
            && !matches!(running.host.group.child().try_wait(), Ok(None))
        {
            self.running = None;
        }
        // Kept data is checked before anything else can fail, and a launch that does not ask
        // for it drops what was kept.
        if args.keep_data {
            self.check_keep_data(&args, &project)?;
        } else {
            self.kept = None;
        }
        let unsupported = |message: &str| {
            ToolError::new(ErrorCode::Unsupported, message)
                .with("mode", args.mode)
                .with("tool", "launch")
        };
        // Headless shares the host's network and cannot leave it; session always gets a
        // private one, cut off unless pasta is asked for.
        let network = match (args.mode, args.network) {
            (Mode::Headless, None | Some(Network::Host)) => Network::Host,
            (Mode::Headless, Some(_)) => {
                return Err(unsupported(
                    "headless mode runs on the host network; omit `network` or pass `host`",
                ));
            }
            (Mode::Session, Some(Network::Host)) => {
                return Err(ToolError::new(
                    ErrorCode::InvalidArgument,
                    "session mode never runs on the host network; pass `none` or `pasta`",
                ));
            }
            (Mode::Session, chosen) => chosen.unwrap_or(Network::None),
        };
        // The session app reads the private KDE session's own colour scheme; nothing sets it.
        if args.mode == Mode::Session && args.appearance.is_some() {
            return Err(unsupported(
                "`appearance` is headless only; omit it in session mode",
            ));
        }
        // Host ports only make sense through pasta; the X11 TCP ports would reach the desktop.
        let bad_ports = |why: &str| ToolError::new(ErrorCode::InvalidArgument, why);
        let never_pasta =
            args.mode == Mode::Headless || args.network.is_some_and(|n| n != Network::Pasta);
        if !args.host_ports.is_empty() && never_pasta {
            return Err(bad_ports(
                "`host_ports` needs session mode with `network: pasta`",
            ));
        }
        if args
            .host_ports
            .iter()
            .any(|&port| port == 0 || (6000..=6063).contains(&port))
        {
            return Err(bad_ports(
                "`host_ports` refuses port 0 and the X11 ports 6000-6063",
            ));
        }
        if args.mode == Mode::Session {
            preflight(&self.tool_path, network)?;
        }
        // Checked before `replace` closes anything, so a refused path never costs the running
        // app; it needs no config. Session args naming host paths are bound read-write.
        if args.mode == Mode::Session {
            arg_binds(&args.args).map_err(|why| {
                ToolError::new(ErrorCode::InvalidArgument, why).with("field", "args")
            })?;
        }
        #[cfg(test)]
        if let Some(hook) = &mut self.after_arg_check {
            hook();
        }
        if let Some(running) = &self.running {
            if !args.replace {
                return Err(ToolError::new(
                    ErrorCode::AlreadyRunning,
                    "an app is already running; close it or pass replace: true",
                )
                .with("pid", running.host.pid));
            }
            // close drops the old app whatever its outcome, which is all replace needs.
            let _ = self.close(args.keep_data);
        }
        let config = Config::load(&project)?;
        let section = config.section(args.mode)?;
        // A session launch that names no network takes the config's default, checked like an
        // explicit one.
        let explicit = network;
        let network = match (args.mode, args.network) {
            (Mode::Session, None) => section.network.unwrap_or(Network::None),
            _ => network,
        };
        if !args.host_ports.is_empty() && network != Network::Pasta {
            return Err(bad_ports(
                "`host_ports` needs session mode with `network: pasta`",
            ));
        }
        if network != explicit {
            preflight(&self.tool_path, network)?;
        }
        let sandboxed = sandbox_network(network);
        let rate = refresh_hz(args.refresh_hz, section.refresh_hz);
        // Rounded as the agent rounds, so the virtual output matches the requested size.
        let output = sandbox::Output::new(
            args.width.round() as u32,
            args.height.round() as u32,
            args.scale,
        )
        .with_refresh_hz(rate);
        if args.mode == Mode::Session {
            check_output(&output)?;
        }
        let build = if args.build {
            run_build(&section.build, &project)?
        } else {
            Duration::ZERO
        };
        // Checked again once the old app is gone and the build done, each source fixed to the
        // inode checked now; the agent refuses a bind naming another inode once mounted.
        let binds = match args.mode {
            Mode::Session => session_binds(&section.binds, &args.args)?,
            _ => Vec::new(),
        };
        // Session dirs always sit under /tmp so the private runtime path stays short enough for
        // KIO's socket names, whatever TMPDIR is.
        let temp = match args.mode {
            Mode::Session => Path::new("/tmp"),
            _ => self.temp.as_path(),
        };
        // A kept dir is only taken now that the config and build are fine; every failure
        // below parks it again.
        let kept = if args.keep_data {
            self.kept.take()
        } else {
            None
        };
        let (dir, kept_stage) = match kept {
            Some(Kept { dir, stage, .. }) => match dir.reuse() {
                Ok(()) => (dir, stage),
                Err(e) => {
                    let mode = args.mode;
                    self.kept = Some(Kept {
                        dir,
                        mode,
                        stage,
                        project,
                    });
                    return Err(ToolError::new(
                        ErrorCode::LaunchFailed,
                        format!("cannot reuse the kept data: {e}"),
                    ));
                }
            },
            None => {
                let dir = LaunchDir::create(temp).map_err(|e| {
                    ToolError::new(
                        ErrorCode::LaunchFailed,
                        format!("cannot create a launch directory: {e}"),
                    )
                })?;
                (dir, None)
            }
        };
        let reused = args.keep_data;
        let start = Instant::now();
        let started = (|| {
            let mut params =
                LaunchParams::new(args.width, args.height, args.scale, dir.data(), args.args);
            params.settle_ms = args.settle_ms;
            params.refresh_hz = rate;
            params.reused = reused;
            params.appearance = args.appearance.map(Appearance::from).unwrap_or_default();
            if args.mode == Mode::Session {
                let failed = |what: &str, e: std::io::Error| {
                    let error = ToolError::new(ErrorCode::LaunchFailed, format!("{what}: {e}"));
                    with_in_the_way(error, &e)
                };
                let exe =
                    std::env::current_exe().map_err(|e| failed("cannot find the server", e))?;
                // A `cargo install` over a running server leaves a dead path that bwrap cannot bind.
                if exe_was_replaced(&exe) {
                    return Err(ToolError::new(
                        ErrorCode::LaunchFailed,
                        "the gpui-pilot binary was replaced on disk since this server started; \
                         restart the MCP server",
                    ));
                }
                let command = session_command(
                    section,
                    &binds,
                    &project,
                    &dir,
                    &exe,
                    output,
                    sandboxed,
                    &args.host_ports,
                    &env,
                )
                .map_err(|e| failed("cannot prepare the sandbox", e))?;
                let timeouts = Timeouts {
                    hello: self.timeouts.hello + SESSION_HELLO_EXTRA,
                    ..self.timeouts
                };
                let (host, window) = start_host(command, &dir, params, PROTOCOL_VERSION, timeouts)?;
                // Dropping the host kills its group, so the sandbox is gone before the error.
                if let Err(error) = check_refresh(output.expected_refresh_mhz(), host.refresh_mhz) {
                    drop(host);
                    return Err(error.with("log_tail", log_tail(&dir)));
                }
                Ok((host, window))
            } else {
                spawn_host(section, &project, &dir, params, &env, self.timeouts)
            }
        })();
        let (host, window) = match started {
            Ok(started) => started,
            Err(error) => {
                if reused {
                    let (mode, stage) = (args.mode, kept_stage);
                    self.kept = Some(Kept {
                        dir,
                        mode,
                        stage,
                        project,
                    });
                }
                return Err(error);
            }
        };
        let start_ms = start.elapsed().as_millis() as u64;
        // A relaunch may name different paths, so the stage is always rebuilt from this
        // launch's binds, numbering picks on from the kept one.
        let stage = (args.mode == Mode::Session).then(|| {
            let mounts: Vec<_> = binds.iter().map(|checked| checked.bind.clone()).collect();
            let stage = Stage::new(&dir, &mounts);
            match &kept_stage {
                Some(kept) => stage.continue_from(kept),
                None => stage,
            }
        });
        // Session apps run in the sandbox's pid namespace; one /proc pass finds their outer pid.
        let host_pid = match args.mode {
            Mode::Session => crate::procs::host_pid(host.group.id(), host.pid),
            _ => Some(host.pid),
        };
        let result = with_host_pid(
            json!({
            "mode": args.mode,
            "network": network,
            "pid": host.pid,
            "window": window,
            "data_dir": dir.data(),
            "reused": reused,
            "build_ms": build.as_millis() as u64,
            "start_ms": start_ms,
            "refresh_hz": host.refresh_mhz as f64 / 1000.0,
            "settled": host.settled,
            }),
            host_pid,
        );
        // Only a started host ends the old app, so only then do its secrets stop mattering.
        self.secrets.clear();
        self.running = Some(Running {
            host,
            dir,
            shots: 0,
            stage,
            mode: args.mode,
            project,
        });
        Ok(result)
    }

    /// The `keep_data` rules: a replaced app must be in the requested mode, and with nothing
    /// running a kept dir of that mode must exist. Either way the data must come from the
    /// launch's `project`, so one branch's data never meets another branch's build.
    fn check_keep_data(&self, args: &LaunchArgs, project: &Path) -> Result<(), ToolError> {
        let invalid = |message: String| ToolError::new(ErrorCode::InvalidArgument, message);
        let from = match (&self.running, &self.kept) {
            (Some(running), _) if args.replace => Some(&running.project),
            (None, Some(kept)) => Some(&kept.project),
            _ => None,
        };
        if let Some(from) = from
            && from != project
        {
            return Err(invalid(format!(
                "the kept data is from the project at {}; launch from it to reuse the data",
                from.display()
            ))
            .with("field", "project_dir"));
        }
        match (&self.running, &self.kept) {
            (Some(running), _) if args.replace && running.mode != args.mode => {
                Err(invalid(format!(
                    "the running app is in {} mode; its data cannot start a {} app",
                    mode_name(running.mode),
                    mode_name(args.mode)
                )))
            }
            (None, None) => Err(invalid(
                "no kept data; close with keep_data first".to_owned(),
            )),
            (None, Some(kept)) if kept.mode != args.mode => Err(invalid(format!(
                "the kept data is from a {} app; launch in {} mode",
                mode_name(kept.mode),
                mode_name(kept.mode)
            ))),
            _ => Ok(()),
        }
    }

    /// Forwards `request`, waiting up to `budget + REPLY_MARGIN`.
    pub fn call(&mut self, request: Request, budget: Duration) -> Result<Reply, ToolError> {
        let running = self.running.as_mut().ok_or_else(not_running)?;
        refuse_unsupported(&request, running.host.version)?;
        let limit = budget + REPLY_MARGIN;
        match running.host.backend.call(request, limit) {
            Err(BackendError::Closed) => Err(self.crashed()),
            outcome => reply_of(outcome, limit),
        }
    }

    /// Types `args.text`; with `args.redact`, or when the host reports the focused input
    /// masked, the result and any error carry `<redacted N chars>` instead of the text.
    pub fn type_text(&mut self, args: TypeArgs) -> Result<Value, ToolError> {
        let budget = Duration::from_millis(args.timeout_ms.saturating_add(args.settle_ms));
        let (text, redact) = (args.text.clone(), args.redact);
        // Remembered before sending: an error reply cannot say whether the input was masked,
        // so the text stays a secret unless the host answers that it was not.
        let forms = secret_forms(&text);
        let known: Vec<bool> = forms.iter().map(|f| self.secrets.contains(f)).collect();
        for form in &forms {
            self.remember(form);
        }
        match self.type_chunks(args, budget) {
            Ok(reply) => {
                let result = typed_result(&reply, &text, redact);
                if result.get("redacted").is_none() {
                    for (form, _) in forms.iter().zip(known).filter(|(_, known)| !known) {
                        self.secrets.retain(|s| s != form);
                    }
                }
                Ok(result)
            }
            Err(error) if redact => Err(scrub_error(error, &text)),
            Err(error) => Err(error),
        }
    }

    /// Forwards a `compose` and reports its reply with `marked` bounded as a node value. As
    /// in `type_text`, `args.redact` or a masked input puts `<redacted N chars>` in place of
    /// the text and the preedit, and keeps the text remembered for scrubbing.
    pub fn compose(&mut self, args: ComposeArgs) -> Result<Value, ToolError> {
        let budget = Duration::from_millis(args.timeout_ms.saturating_add(args.settle_ms));
        let (text, redact) = (args.text.clone(), args.redact);
        // Remembered before sending, since an error cannot say whether the input was masked.
        let known = text.as_ref().is_some_and(|t| self.secrets.contains(t));
        if let Some(text) = &text {
            self.remember(text);
        }
        let request = args.request();
        let reply = match self.call(request.clone(), budget) {
            Ok(reply) => reply,
            Err(error) => match (&text, redact) {
                (Some(text), true) => return Err(scrub_error(error, text)),
                _ => return Err(name_idle_deactivate_host(&request, error)),
            },
        };
        let mut result = structured(&reply);
        if redact || matches!(reply, Reply::Compose { masked: true, .. }) {
            if let Some(text) = &text {
                result["redacted"] = json!(redacted(text));
            }
            if let Some(Value::String(marked)) = result.get("marked") {
                result["marked"] = json!(redacted(marked));
            }
        } else if let Some(text) = text.filter(|_| !known) {
            self.secrets.retain(|s| *s != text);
        }
        if let Value::Object(fields) = &mut result {
            cut(fields, "marked");
        }
        Ok(result)
    }

    /// Sends a long `type` as `TYPE_CHUNK_CHARS` pieces, each with its own reply deadline, in
    /// either backend. The focusing click rides the first piece and only the last one settles,
    /// so a text of one chunk or less is a single plain call. A failure reports a lower bound on
    /// the characters typed, since the failing chunk may be partly typed.
    fn type_chunks(&mut self, args: TypeArgs, budget: Duration) -> Result<Reply, ToolError> {
        let headless = self
            .running
            .as_ref()
            .is_some_and(|r| r.mode == Mode::Headless);
        if headless && args.text.contains(['\n', '\r']) {
            return self.type_lines(args);
        }
        if self.running.is_none() || args.text.chars().count() <= TYPE_CHUNK_CHARS {
            return self.call(args.request(), budget);
        }
        let total = args.text.chars().count();
        let mut target = args.target.map(Into::into);
        let mut typed = 0;
        let mut typed_bytes = 0;
        let mut masked = false;
        let mut settled = false;
        for piece in type_pieces(&args.text, args.timeout_ms, args.settle_ms) {
            let budget = Duration::from_millis(piece.timeout_ms.saturating_add(piece.settle_ms));
            let length = piece.text.chars().count();
            let bytes = piece.text.len();
            let request = Request::Type {
                text: piece.text,
                target: target.take(),
                timeout_ms: piece.timeout_ms,
                settle_ms: piece.settle_ms,
            };
            match self.call(request, budget) {
                Ok(Reply::Type {
                    settled: done,
                    masked: hidden,
                }) => {
                    masked |= hidden;
                    settled = done;
                    typed += length;
                    typed_bytes += bytes;
                }
                Ok(other) => {
                    return Err(ToolError::new(
                        ErrorCode::Internal,
                        format!("unexpected reply {other:?}"),
                    ));
                }
                Err(error) => {
                    // The app may echo the answered pieces and any part of the failing one, and
                    // the scrub matches whole texts, so every prefix it could hold stays secret.
                    let failing = &args.text[typed_bytes..typed_bytes + bytes];
                    let ends = failing.char_indices().map(|(at, _)| at).chain([bytes]);
                    for end in ends {
                        self.remember(&args.text[..typed_bytes + end]);
                    }
                    return Err(typed_progress(error, typed, total));
                }
            }
        }
        Ok(Reply::Type { settled, masked })
    }

    /// Types a headless text with line breaks as the steps of `type_steps`, pressing Enter for
    /// each break as session does. A failure reports the characters before the failing step and
    /// remembers every form of every prefix the app could hold, as `type_chunks` does.
    fn type_lines(&mut self, args: TypeArgs) -> Result<Reply, ToolError> {
        let total = args.text.chars().count();
        let mut target = args.target.map(Into::into);
        let mut masked = false;
        let mut settled = false;
        for step in type_steps(&args.text, args.timeout_ms, args.settle_ms) {
            let budget = Duration::from_millis(step.timeout_ms.saturating_add(step.settle_ms));
            let request = match step.stroke {
                Stroke::Text(text) => Request::Type {
                    text,
                    target: target.take(),
                    timeout_ms: step.timeout_ms,
                    settle_ms: step.settle_ms,
                },
                Stroke::Enter(presses) => Request::Key {
                    keys: vec!["enter"; presses].join(" "),
                    settle_ms: step.settle_ms,
                    phase: None,
                },
            };
            let pressed = matches!(request, Request::Key { .. });
            match (pressed, self.call(request, budget)) {
                (
                    false,
                    Ok(Reply::Type {
                        settled: done,
                        masked: hidden,
                    }),
                ) => {
                    masked |= hidden;
                    settled = done;
                }
                (true, Ok(Reply::Key { settled: done, .. })) => settled = done,
                (_, Ok(other)) => {
                    return Err(ToolError::new(
                        ErrorCode::Internal,
                        format!("unexpected reply {other:?}"),
                    ));
                }
                (_, Err(error)) => {
                    let failing = &args.text[step.span.clone()];
                    let ends = failing.char_indices().map(|(at, _)| at);
                    for end in ends.chain([failing.len()]) {
                        for form in secret_forms(&args.text[..step.span.start + end]) {
                            self.remember(&form);
                        }
                    }
                    let typed = args.text[..step.span.start].chars().count();
                    return Err(typed_progress(error, typed, total));
                }
            }
        }
        Ok(Reply::Type { settled, masked })
    }

    /// The texts `type` has redacted so far, for scrubbing from every reply.
    pub fn secrets(&self) -> &[String] {
        &self.secrets
    }

    fn remember(&mut self, text: &str) {
        if !text.is_empty() && !self.secrets.iter().any(|s| s == text) {
            self.secrets.push(text.to_owned());
        }
    }

    /// `{ closed: false, settled }`, or after a closed window (or a lost connection during the
    /// call) the `close` teardown's result with `closed: true`.
    pub fn close_window(&mut self, args: CloseArgs) -> Result<Value, ToolError> {
        let running = self.running.as_mut().ok_or_else(not_running)?;
        let budget = Duration::from_millis(args.timeout_ms.saturating_add(args.settle_ms));
        let limit = budget + REPLY_MARGIN;
        // A backend that closed its window ends itself, so a lost connection here is the
        // close succeeding, not a crash.
        match running.host.backend.call(args.window_request(), limit) {
            Err(BackendError::Closed) => {}
            outcome => match reply_of(outcome, limit)? {
                Reply::CloseWindow { closed: true, .. } => {}
                reply @ Reply::CloseWindow { closed: false, .. } => return Ok(structured(&reply)),
                other => {
                    return Err(ToolError::new(
                        ErrorCode::Internal,
                        format!("unexpected reply {other:?}"),
                    ));
                }
            },
        }
        let mut result = self.close(args.keep_data)?;
        result["closed"] = json!(true);
        Ok(result)
    }

    /// Forwards a `PickFile` built by `PickFileArgs::request`, budgeting `settle_ms` plus, in
    /// session mode, `timeout_ms`. Relative answer paths resolve against `base`. The result is
    /// the reply's fields, plus `paths` when an open or save answer carried mapped paths.
    pub fn pick_file(&mut self, request: Request) -> Result<Value, ToolError> {
        let request = match request {
            Request::PickFile {
                answer: PickAnswer::Paths(paths),
                settle_ms,
                timeout_ms,
            } => Request::PickFile {
                answer: PickAnswer::Paths(paths.iter().map(|p| absolute(self.base(), p)).collect()),
                settle_ms,
                timeout_ms,
            },
            other => other,
        };
        let running = self.running.as_mut().ok_or_else(not_running)?;
        // Paths are staged before the call, which needs the driver back.
        let (request, paths) = pick_request(request, running.stage.as_mut())?;
        let budget = match &request {
            Request::PickFile {
                settle_ms,
                timeout_ms,
                ..
            } => settle_ms.saturating_add(timeout_ms.unwrap_or(0)),
            _ => 0,
        };
        let reply = self.call(request, Duration::from_millis(budget))?;
        let mut result = structured(&reply);
        if let (
            Reply::PickFile {
                answered: Answered::Open | Answered::Save,
                ..
            },
            Some(paths),
        ) = (&reply, paths)
        {
            result["paths"] = json!(paths);
        }
        Ok(result)
    }

    /// Forgets the app whose socket closed, reporting its log and, once it exits, its code.
    fn crashed(&mut self) -> ToolError {
        let Some(mut running) = self.running.take() else {
            return not_running();
        };
        let status = wait_for_exit(running.host.group.child(), CRASH_WAIT);
        let mut error = ToolError::new(ErrorCode::AppCrashed, "the app closed its connection")
            .with("log_tail", log_tail(&running.dir));
        if let Some(code) = status.and_then(|s| s.code()) {
            error = error.with("exit_code", code);
        }
        error
    }

    /// The structured result (`w`, `h`, `scale`, and `saved_to` when asked) and the PNG bytes.
    pub fn screenshot(&mut self, args: ScreenshotArgs) -> Result<(Value, Vec<u8>), ToolError> {
        let running = self.running.as_mut().ok_or_else(not_running)?;
        let internal = |message: String| ToolError::new(ErrorCode::Internal, message);
        // The host always writes into the launch directory, the one place a sandboxed agent
        // can reach; a pre-created private file keeps the shot at mode 0600 there.
        running.shots += 1;
        let path = running
            .dir
            .path()
            .join(format!("shot-{}.png", running.shots));
        let file = private_file(&path).map_err(|e| {
            with_in_the_way(
                internal(format!("cannot create {}: {e}", path.display())),
                &e,
            )
        })?;
        let request = Request::Screenshot {
            target: args.target.map(Target::from),
            path: path.clone(),
        };
        let reply = self.call(request, SCREENSHOT_BUDGET)?;
        let Reply::Screenshot { w, h, .. } = reply else {
            return Err(internal(format!("unexpected reply {reply:?}")));
        };
        let mut result = structured(&reply);
        // The backend rewrites the inode we created; the app may have swapped the name since.
        let png = read_shot(&file, w, h)
            .map_err(|e| internal(format!("cannot read {}: {e}", path.display())))?;
        if let Some(save_to) = &args.save_to {
            let save_to = absolute(self.base(), save_to);
            std::fs::write(&save_to, &png)
                .map_err(|e| internal(format!("writing {}: {e}", save_to.display())))?;
            result["saved_to"] = json!(save_to);
        }
        Ok((result, png))
    }

    /// `{ exit_code?, log_tail, data_dir? }`; `data_dir` only when `keep_data` parked the dir.
    pub fn close(&mut self, keep_data: bool) -> Result<Value, ToolError> {
        let mut running = self.running.take().ok_or_else(not_running)?;
        // The reply does not matter: end of stream also stops the host.
        let _ = running.host.backend.call(Request::Close, CLOSE_LIMIT);
        running.host.backend.shutdown();
        let status = wait_for_exit(running.host.group.child(), EXIT_WAIT);
        let mut result = json!({ "log_tail": log_tail(&running.dir) });
        // Dropping the host kills whatever is left of the group before the dir can go.
        let Running {
            host,
            dir,
            stage,
            mode,
            project,
            ..
        } = running;
        drop(host);
        if keep_data {
            result["data_dir"] = json!(dir.data());
            self.kept = Some(Kept {
                dir,
                mode,
                stage,
                project,
            });
        }
        if let Some(code) = status.and_then(|s| s.code()) {
            result["exit_code"] = json!(code);
        }
        Ok(result)
    }
}

/// The PNG signature every shot starts with.
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// Room past the raw pixels a PNG of them may take (headers, poor compression).
const SHOT_SLACK: u64 = 1 << 20;

/// The shot in `file`: a regular file no larger than `w` by `h` RGBA pixels plus
/// `SHOT_SLACK`, starting with the PNG signature. Anything else is an error message.
fn read_shot(file: &File, w: u32, h: u32) -> Result<Vec<u8>, String> {
    let meta = file.metadata().map_err(|e| e.to_string())?;
    // The reply's size is the backend's word, so the bound saturates instead of overflowing.
    let bound = u64::from(w)
        .saturating_mul(u64::from(h))
        .saturating_mul(4)
        .saturating_add(SHOT_SLACK);
    if !meta.file_type().is_file() || meta.len() > bound {
        return Err(format!("{} bytes for a {w}x{h} shot", meta.len()));
    }
    let png = read_span(file, 0, meta.len()).map_err(|e| e.to_string())?;
    if !png.starts_with(PNG_SIGNATURE) {
        return Err("not a PNG".to_owned());
    }
    Ok(png)
}

/// `result` with `host_pid` added when known; unchanged (the key absent) when `None`, since
/// `json!` would write `null`.
fn with_host_pid(mut result: Value, host_pid: Option<u32>) -> Value {
    if let Some(pid) = host_pid {
        result["host_pid"] = json!(pid);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::config::CONFIG_FILE;
    use crate::launch::ProcessGroup;
    use crate::launch::tests::short_temp;
    use gpui_pilot_protocol::{
        A11Y_FRAMES_VERSION, COMPOSE_VERSION, HOLD_VERSION, KeyPhase, MIN_HOST_VERSION, Modifier,
        PICK_FAIL_VERSION, PickAnswer, Request,
    };
    use serde_json::json;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::CommandExt;

    #[test]
    fn an_unknown_host_pid_is_left_out_and_a_known_one_added() {
        let reply = json!({"mode": "session", "pid": 7});
        let unknown = with_host_pid(reply.clone(), None);
        assert_eq!(unknown, reply);
        assert!(unknown.get("host_pid").is_none(), "{unknown}");
        let known = with_host_pid(reply, Some(4242));
        assert_eq!(known["host_pid"], json!(4242));
        assert_eq!(known["pid"], json!(7));
    }

    #[test]
    fn a_failing_pick_is_refused_for_a_host_before_protocol_thirteen() {
        let pick = |answer| Request::PickFile {
            answer,
            settle_ms: 0,
            timeout_ms: None,
        };
        for old in [7, 12] {
            let error = refuse_unsupported(&pick(PickAnswer::Fail("x".into())), old).unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unsupported);
            assert!(
                error.error.message.contains("`fail`")
                    && error.error.message.contains("v0.10.0")
                    && error.error.message.contains(&format!("protocol {old}")),
                "{}",
                error.error.message
            );
            assert!(refuse_unsupported(&pick(PickAnswer::Cancel), old).is_ok());
        }
        assert!(refuse_unsupported(&pick(PickAnswer::Fail("x".into())), PICK_FAIL_VERSION).is_ok());
    }

    #[test]
    fn frames_with_a11y_is_refused_for_a_host_before_protocol_twelve() {
        let start = |a11y| Request::FramesStart { idle_ms: 100, a11y };
        for old in [7, 11] {
            let error = refuse_unsupported(&start(true), old).unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unsupported);
            assert!(
                error.error.message.contains("a11y")
                    && error.error.message.contains("v0.9.0")
                    && error.error.message.contains(&format!("protocol {old}")),
                "{}",
                error.error.message
            );
            assert!(refuse_unsupported(&start(false), old).is_ok());
        }
        assert!(refuse_unsupported(&start(true), A11Y_FRAMES_VERSION).is_ok());
    }

    #[test]
    fn a_failed_chunk_reports_a_lower_bound_on_the_characters_typed() {
        let error = typed_progress(ToolError::new(ErrorCode::Timeout, "no reply"), 80, 300);
        assert_eq!(error.details["typed"], json!(80));
        assert!(
            error
                .error
                .message
                .contains("at least 80 of 300 characters were typed; the chunk that failed may be partly typed"),
            "{}",
            error.error.message
        );
    }

    #[test]
    fn forty_characters_are_one_piece_with_click_and_settle_together() {
        let pieces = type_pieces(&"a".repeat(40), 500, 200);
        assert_eq!(pieces.len(), 1);
        assert_eq!((pieces[0].timeout_ms, pieces[0].settle_ms), (500, 200));
    }

    #[test]
    fn forty_one_characters_split_forty_and_one() {
        let pieces = type_pieces(&"a".repeat(41), 500, 200);
        let lens: Vec<usize> = pieces.iter().map(|p| p.text.chars().count()).collect();
        assert_eq!(lens, [40, 1]);
        assert_eq!((pieces[0].timeout_ms, pieces[0].settle_ms), (500, 0));
        assert_eq!((pieces[1].timeout_ms, pieces[1].settle_ms), (0, 200));
    }

    #[test]
    fn a_crlf_across_the_cut_stays_in_one_piece() {
        let text = format!("{}\r\n{}", "a".repeat(39), "b".repeat(10));
        let pieces = type_pieces(&text, 0, 0);
        let texts: Vec<&str> = pieces.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(texts, [&text[..41], &text[41..]]);
    }

    #[test]
    fn multibyte_text_splits_on_char_boundaries_only() {
        // Two bytes, three bytes, four bytes, and a base letter plus a combining accent; the
        // host types one keystroke per char, so char boundaries are the right cut.
        let text = "é漢😀e\u{301}".repeat(23);
        let pieces = type_pieces(&text, 0, 0);
        assert!(
            pieces
                .iter()
                .all(|p| p.text.chars().count() <= TYPE_CHUNK_CHARS)
        );
        let joined: String = pieces.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(joined, text);
        assert_eq!(pieces[0].text.chars().count(), 40);
    }

    /// What a step sends, for comparing plans: the text or the number of Enter presses, with
    /// the timeout and settle it carries.
    fn sent(steps: &[TypeStep]) -> Vec<(String, u64, u64)> {
        steps
            .iter()
            .map(|step| match &step.stroke {
                Stroke::Text(text) => (format!("type {text:?}"), step.timeout_ms, step.settle_ms),
                Stroke::Enter(n) => (format!("enter x{n}"), step.timeout_ms, step.settle_ms),
            })
            .collect()
    }

    #[test]
    fn text_without_a_line_break_plans_exactly_the_type_pieces() {
        let texts = [
            String::new(),
            "abc".to_owned(),
            "a".repeat(40),
            "a".repeat(41),
            "é漢😀e\u{301}".repeat(23),
        ];
        for text in texts {
            let steps = type_steps(&text, 500, 200);
            let pieces: Vec<(String, u64, u64)> = type_pieces(&text, 500, 200)
                .into_iter()
                .map(|p| (format!("type {:?}", p.text), p.timeout_ms, p.settle_ms))
                .collect();
            assert_eq!(sent(&steps), pieces, "{text:?}");
        }
    }

    #[test]
    fn line_breaks_plan_enter_presses_between_text_pieces() {
        let plan = |text: &str| sent(&type_steps(text, 500, 200));
        let t = |text: &str, timeout, settle| (format!("type {text:?}"), timeout, settle);
        let e = |n, settle| (format!("enter x{n}"), 0, settle);
        assert_eq!(plan("\n"), [t("", 500, 0), e(1, 200)]);
        assert_eq!(plan("a\n"), [t("a", 500, 0), e(1, 200)]);
        assert_eq!(plan("\n\na"), [t("", 500, 0), e(2, 0), t("a", 0, 200)]);
        assert_eq!(plan("a\r\nb"), [t("a", 500, 0), e(1, 0), t("b", 0, 200)]);
        assert_eq!(plan("a\n\rb"), [t("a", 500, 0), e(2, 0), t("b", 0, 200)]);
        assert_eq!(plan("a\r\rb"), [t("a", 500, 0), e(2, 0), t("b", 0, 200)]);
        assert_eq!(
            plan("a\nb\nc"),
            [
                t("a", 500, 0),
                e(1, 0),
                t("b", 0, 0),
                e(1, 0),
                t("c", 0, 200)
            ]
        );
    }

    #[test]
    fn a_long_line_is_chunked_and_a_long_run_of_breaks_is_capped_per_press() {
        let text = format!("{}\n{}", "a".repeat(41), "\r\n".repeat(41));
        let steps = type_steps(&text, 500, 200);
        let t = |text: String, timeout, settle| (format!("type {text:?}"), timeout, settle);
        let e = |n, settle| (format!("enter x{n}"), 0, settle);
        assert_eq!(
            sent(&steps),
            [
                t("a".repeat(40), 500, 0),
                t("a".into(), 0, 0),
                e(40, 0),
                e(2, 200)
            ]
        );
        // The spans tile the text, so a failing step knows what was typed before it.
        let mut at = 0;
        for step in &steps {
            assert_eq!(step.span.start, at);
            at = step.span.end;
        }
        assert_eq!(at, text.len());
        assert_eq!(steps[3].span, 42 + 39 * 2..text.len());
    }

    #[test]
    fn the_secret_forms_of_a_text_add_each_line_and_the_lines_joined() {
        assert_eq!(secret_forms("hunter2"), ["hunter2"]);
        assert_eq!(
            secret_forms("pass\r\nword\n"),
            ["pass\r\nword\n", "pass", "word", "password", "pass\nword\n"]
        );
        // A textarea stores every break as LF, so a short-lined CR text is kept in that form.
        assert_eq!(
            secret_forms("ab\r\ncd\re"),
            ["ab\r\ncd\re", "ab", "cd", "e", "abcde", "ab\ncd\ne"]
        );
        assert_eq!(secret_forms("\n"), ["\n"]);
    }

    fn fixture(config: Option<&str>) -> (Driver, tempfile::TempDir) {
        let root = short_temp();
        if let Some(text) = config {
            std::fs::write(root.path().join(CONFIG_FILE), text).unwrap();
        }
        let quick = Timeouts {
            socket: Duration::from_millis(300),
            hello: Duration::from_secs(1),
        };
        let driver = Driver::new(root.path().to_path_buf(), root.path().to_path_buf(), quick);
        (driver, root)
    }

    fn launch(value: Value) -> LaunchArgs {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn an_unmeasured_refresh_rate_fails_before_the_config() {
        let (mut driver, _root) = fixture(None);
        let code = |driver: &mut Driver, hz: u32| {
            let args = launch(json!({"mode": "headless", "refresh_hz": hz}));
            driver.launch(args).unwrap_err()
        };
        for hz in [60, 120, 144, 240] {
            assert_eq!(
                code(&mut driver, hz).code(),
                ErrorCode::InvalidConfig,
                "{hz} passes; the config is missing"
            );
        }
        for hz in [0, 30, 75, 165] {
            let error = code(&mut driver, hz);
            assert_eq!(error.code(), ErrorCode::InvalidArgument, "{hz}");
            assert_eq!(error.details["field"], json!("refresh_hz"));
        }
    }

    #[test]
    fn the_launch_rate_beats_the_mode_config_which_beats_144() {
        assert_eq!(refresh_hz(Some(60), Some(240)), 60);
        assert_eq!(refresh_hz(None, Some(240)), 240);
        assert_eq!(refresh_hz(None, None), 144);
    }

    #[test]
    fn a_stalled_backend_is_a_timeout_that_says_to_relaunch() {
        let stalled = Err(BackendError::Stalled("the host stopped reading"));
        let error = reply_of(stalled, Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Timeout);
        let message = &error.error.message;
        assert!(
            message.contains("the host stopped reading") && message.contains("launch it again"),
            "{message}"
        );
    }

    #[test]
    fn requests_before_launch_are_not_running() {
        let (mut driver, _root) = fixture(None);
        let key = Request::Key {
            keys: "escape".into(),
            settle_ms: 0,
            phase: None,
        };
        assert_eq!(
            driver.call(key, Duration::ZERO).unwrap_err().code(),
            ErrorCode::NotRunning
        );
        assert_eq!(
            driver.close(false).unwrap_err().code(),
            ErrorCode::NotRunning
        );
        let shot = ScreenshotArgs {
            target: None,
            save_to: None,
        };
        assert_eq!(
            driver.screenshot(shot).unwrap_err().code(),
            ErrorCode::NotRunning
        );
    }

    #[test]
    fn a_headless_pick_never_carries_the_timeout() {
        let request = Request::PickFile {
            answer: PickAnswer::Cancel,
            settle_ms: 5,
            timeout_ms: Some(10_000),
        };
        let (sent, paths) = pick_request(request, None).unwrap();
        assert_eq!(
            sent,
            Request::PickFile {
                answer: PickAnswer::Cancel,
                settle_ms: 5,
                timeout_ms: None
            }
        );
        assert_eq!(paths, None);
    }

    #[test]
    fn a_session_pick_maps_its_paths_and_keeps_the_timeout() {
        let parent = crate::launch::tests::short_temp();
        let dir = crate::launch::LaunchDir::create(parent.path()).unwrap();
        std::fs::create_dir_all(dir.pick_in()).unwrap();
        std::fs::create_dir_all(dir.pick_out()).unwrap();
        let mut stage = Stage::new(&dir, &[]);
        let outside = crate::launch::tests::short_temp();
        let file = outside.path().join("in.txt");
        std::fs::write(&file, "x").unwrap();
        let request = Request::PickFile {
            answer: PickAnswer::Paths(vec![file]),
            settle_ms: 5,
            timeout_ms: Some(700),
        };
        let (sent, paths) = pick_request(request, Some(&mut stage)).unwrap();
        let staged = vec![dir.pick_in().join("1/in.txt")];
        assert_eq!(
            sent,
            Request::PickFile {
                answer: PickAnswer::Paths(staged.clone()),
                settle_ms: 5,
                timeout_ms: Some(700)
            }
        );
        assert_eq!(paths, Some(staged));
        let cancel = Request::PickFile {
            answer: PickAnswer::Cancel,
            settle_ms: 5,
            timeout_ms: Some(700),
        };
        assert_eq!(
            pick_request(cancel.clone(), Some(&mut stage)).unwrap(),
            (cancel, None)
        );
    }

    #[test]
    fn pick_file_before_launch_is_not_running() {
        let (mut driver, _root) = fixture(None);
        let request = Request::PickFile {
            answer: PickAnswer::Cancel,
            settle_ms: 0,
            timeout_ms: Some(10),
        };
        assert_eq!(
            driver.pick_file(request).unwrap_err().code(),
            ErrorCode::NotRunning
        );
    }

    #[test]
    fn session_without_the_tools_is_environment_missing_and_headless_pasta_unsupported() {
        let (driver, _root) = fixture(None);
        let mut driver = driver.with_tool_path("/nonexistent".into());
        let error = driver
            .launch(launch(json!({"mode": "session"})))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::EnvironmentMissing);
        assert_eq!(error.details["tool"], json!("bwrap"));
        let error = driver
            .launch(launch(json!({"mode": "headless", "network": "pasta"})))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::Unsupported);
    }

    #[test]
    fn preflight_searches_the_path_the_sandbox_runs_its_tools_with() {
        let (driver, _root) = fixture(None);
        let output = sandbox::Output::new(1280, 800, 1.0);
        let inherited = [("PATH".into(), "/opt/tools/bin:/usr/bin".into())];
        let env = sandbox::Sandbox::new("/tmp/gp-path", output).env(inherited);
        let path = env.into_iter().find(|(key, _)| key == "PATH").unwrap().1;
        assert_eq!(driver.tool_path, path);
    }

    #[test]
    fn session_mode_refuses_an_appearance_before_its_preflight() {
        let (driver, _root) = fixture(None);
        let mut driver = driver.with_tool_path("/nonexistent".into());
        for appearance in ["light", "dark"] {
            let error = driver
                .launch(launch(json!({"mode": "session", "appearance": appearance})))
                .unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unsupported, "{appearance}");
            assert!(
                error.error.message.contains("headless only"),
                "{}",
                error.error.message
            );
        }
        // Headless passes the check; the missing config is what fails.
        let headless = driver.launch(launch(json!({"mode": "headless", "appearance": "light"})));
        assert_eq!(headless.unwrap_err().code(), ErrorCode::InvalidConfig);
    }

    #[test]
    fn host_ports_need_pasta_and_refuse_zero_and_x11() {
        let (driver, _root) = fixture(None);
        let mut driver = driver.with_tool_path("/nonexistent".into());
        for args in [
            json!({"mode": "session", "network": "none", "host_ports": [8080]}),
            json!({"mode": "headless", "host_ports": [8080]}),
            json!({"mode": "session", "network": "pasta", "host_ports": [0]}),
            json!({"mode": "session", "network": "pasta", "host_ports": [6000]}),
            json!({"mode": "session", "network": "pasta", "host_ports": [6063]}),
        ] {
            let error = driver.launch(launch(args.clone())).unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidArgument, "{args}");
        }
    }

    #[test]
    fn headless_runs_on_the_host_network_and_session_never_does() {
        let (mut driver, _root) = fixture(None);
        for network in ["none", "pasta"] {
            let error = driver
                .launch(launch(json!({"mode": "headless", "network": network})))
                .unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unsupported, "{network}");
            assert!(
                error.error.message.contains("host network"),
                "{}",
                error.error.message
            );
        }
        // `host` passes the network check; the missing config is what fails.
        let host = driver.launch(launch(json!({"mode": "headless", "network": "host"})));
        assert_eq!(host.unwrap_err().code(), ErrorCode::InvalidConfig);
        let session = driver.launch(launch(json!({"mode": "session", "network": "host"})));
        assert_eq!(session.unwrap_err().code(), ErrorCode::InvalidArgument);
    }

    #[test]
    fn launch_settle_is_capped_at_twenty_seconds() {
        let (mut driver, _root) = fixture(None);
        let code = |driver: &mut Driver, settle_ms: u64| {
            let args = launch(json!({"mode": "headless", "settle_ms": settle_ms}));
            driver.launch(args).unwrap_err().code()
        };
        // At the cap the check passes and the missing config is what fails.
        assert_eq!(code(&mut driver, 20_000), ErrorCode::InvalidConfig);
        assert_eq!(code(&mut driver, 20_001), ErrorCode::InvalidArgument);
    }

    #[test]
    fn launch_refuses_a_size_or_scale_out_of_range_before_the_config() {
        let (mut driver, _root) = fixture(None);
        let code = |driver: &mut Driver, width: f32, height: f32, scale: f32| {
            let mut args = launch(json!({"mode": "session"}));
            (args.width, args.height, args.scale) = (width, height, scale);
            driver.launch(args).unwrap_err()
        };
        for (w, h, s) in [
            (64.0, 8192.0, 0.5),
            (1280.0, 800.0, 4.0),
            (4096.0, 2048.0, 2.0),
            (1280.0, 800.0, 1.0),
        ] {
            let error = code(&mut driver, w, h, s);
            assert_ne!(error.code(), ErrorCode::InvalidArgument, "{w}x{h}@{s}");
        }
        for (w, h, s, field) in [
            (63.0, 800.0, 1.0, "width"),
            (1280.0, 8193.0, 1.0, "height"),
            (f32::INFINITY, 800.0, 1.0, "width"),
            (1280.0, f32::NAN, 1.0, "height"),
            (4e9, 800.0, 1.0, "width"),
            (1280.0, 800.0, 0.0, "scale"),
            (1280.0, 800.0, 0.49, "scale"),
            (1280.0, 800.0, 4.01, "scale"),
            (1280.0, 800.0, f32::NAN, "scale"),
            (1280.0, 800.0, f32::INFINITY, "scale"),
            (1280.0, 800.0, 1e9, "scale"),
            (8192.0, 800.0, 2.0, "scale"),
            (1280.0, 4097.0, 2.0, "scale"),
        ] {
            let error = code(&mut driver, w, h, s);
            assert_eq!(error.code(), ErrorCode::InvalidArgument, "{w}x{h}@{s}");
            assert_eq!(error.details["field"], json!(field), "{w}x{h}@{s}");
        }
    }

    #[test]
    fn a_width_libxcvt_would_change_is_refused_with_the_nearest_ones() {
        let error =
            check_output(&sandbox::Output::new(1100, 600, 1.0).with_refresh_hz(144)).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidArgument);
        assert_eq!(error.details["field"], json!("width"));
        let message = &error.error.message;
        assert!(
            message.contains("1096") && message.contains("1104"),
            "{message}"
        );
        assert!(message.contains("refresh_hz"), "{message}");
        assert!(
            check_output(&sandbox::Output::new(1100, 600, 1.0)).is_ok(),
            "60 Hz takes any width"
        );
        assert!(check_output(&sandbox::Output::new(1280, 800, 1.5).with_refresh_hz(144)).is_ok());
    }

    #[test]
    fn an_advertised_rate_other_than_the_derived_one_fails_the_launch() {
        assert!(check_refresh(143_832, 143_832).is_ok());
        let error = check_refresh(143_832, 60_000).unwrap_err();
        assert_eq!(error.code(), ErrorCode::LaunchFailed);
        let message = &error.error.message;
        assert!(
            message.contains("143832") && message.contains("60000"),
            "{message}"
        );
    }

    #[test]
    fn a_type_text_is_remembered_before_sending_and_kept_across_a_failed_launch() {
        let (mut driver, _root) = fixture(None);
        let args: TypeArgs = serde_json::from_value(json!({"text": "hunter2"})).unwrap();
        // Not running: the call fails, and masking is unknown, so the text stays remembered.
        assert_eq!(
            driver.type_text(args).unwrap_err().code(),
            ErrorCode::NotRunning
        );
        assert_eq!(driver.secrets(), ["hunter2".to_owned()]);
        // Bad arguments and a missing config both fail before a host starts.
        let bad = driver
            .launch(launch(json!({"mode": "headless", "settle_ms": 999_999})))
            .unwrap_err();
        assert_eq!(bad.code(), ErrorCode::InvalidArgument);
        let unconfigured = driver
            .launch(launch(json!({"mode": "headless"})))
            .unwrap_err();
        assert_eq!(unconfigured.code(), ErrorCode::InvalidConfig);
        assert_eq!(driver.secrets(), ["hunter2".to_owned()]);
    }

    #[test]
    fn launch_reports_config_build_and_start_failures() {
        let (mut driver, _root) = fixture(None);
        assert_eq!(
            driver
                .launch(launch(json!({"mode": "headless"})))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidConfig
        );
        let (mut driver, _root) = fixture(Some(
            "[headless]\nbuild = [\"sh\", \"-c\", \"echo broken; exit 1\"]\nbinary = \"/usr/bin/true\"\n",
        ));
        let error = driver
            .launch(launch(json!({"mode": "headless"})))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::BuildFailed);
        assert_eq!(error.details["log_tail"], json!("broken"));
        let error = driver
            .launch(launch(json!({"mode": "headless", "build": false})))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::LaunchFailed);
        assert_eq!(
            driver.close(false).unwrap_err().code(),
            ErrorCode::NotRunning
        );
    }

    #[test]
    fn a_long_temp_root_fails_the_launch_at_the_socket_limit() {
        let (_, root) = fixture(Some("[headless]\nbinary = \"/usr/bin/true\"\n"));
        let long = root.path().join("t".repeat(100));
        std::fs::create_dir(&long).unwrap();
        let mut driver = Driver::new(root.path().to_path_buf(), long, Timeouts::default());
        let error = driver
            .launch(launch(json!({"mode": "headless", "build": false})))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::LaunchFailed);
        assert!(
            error.error.message.contains("107"),
            "{}",
            error.error.message
        );
    }

    /// Stores `program` as the running host in `mode`, as a launch would; returns its launch dir.
    fn hold(driver: &mut Driver, program: &str, args: &[&str], mode: Mode) -> PathBuf {
        let project = driver.root.clone();
        hold_in(driver, program, args, mode, project, |_| {})
    }

    /// `hold` launched from `project`, with `peer` running on the host's end of the socket.
    fn hold_in(
        driver: &mut Driver,
        program: &str,
        args: &[&str],
        mode: Mode,
        project: PathBuf,
        peer: impl FnOnce(std::os::unix::net::UnixStream) + Send + 'static,
    ) -> PathBuf {
        let child = std::process::Command::new(program)
            .args(args)
            .process_group(0)
            .spawn()
            .unwrap();
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        std::thread::spawn(move || peer(theirs));
        let host = Host {
            pid: child.id(),
            group: ProcessGroup::new(child),
            backend: Backend::new(ours).unwrap(),
            settled: true,
            refresh_mhz: 60_000,
            version: PROTOCOL_VERSION,
        };
        let dir = LaunchDir::create(&driver.temp).unwrap();
        let path = dir.path().to_path_buf();
        driver.running = Some(Running {
            host,
            dir,
            shots: 0,
            stage: None,
            mode,
            project,
        });
        path
    }

    #[test]
    fn a_dead_host_is_forgotten_and_a_live_one_is_already_running() {
        let (mut driver, _root) = fixture(None);
        hold(&mut driver, "/usr/bin/sleep", &["60"], Mode::Headless);
        let busy = driver
            .launch(launch(json!({"mode": "headless"})))
            .unwrap_err();
        assert_eq!(busy.code(), ErrorCode::AlreadyRunning);
        hold(&mut driver, "/usr/bin/true", &[], Mode::Headless);
        std::thread::sleep(Duration::from_millis(200));
        let fresh = driver
            .launch(launch(json!({"mode": "headless"})))
            .unwrap_err();
        assert_eq!(
            fresh.code(),
            ErrorCode::InvalidConfig,
            "the dead host was forgotten"
        );
        assert!(driver.running.is_none());
    }

    #[test]
    fn close_with_keep_data_keeps_the_dir_until_a_fresh_launch() {
        let (mut driver, _root) = fixture(None);
        let path = hold(&mut driver, "/usr/bin/true", &[], Mode::Headless);
        let closed = driver.close(true).unwrap();
        assert_eq!(closed["data_dir"], json!(path.join("data")));
        assert!(path.join("home").is_dir() && path.join("data").is_dir());
        let fresh = driver
            .launch(launch(json!({"mode": "headless"})))
            .unwrap_err();
        assert_eq!(fresh.code(), ErrorCode::InvalidConfig);
        assert!(
            !path.exists(),
            "a launch without keep_data removed the kept dir"
        );
    }

    #[test]
    fn close_without_keep_data_removes_the_dir_and_reports_no_data_dir() {
        let (mut driver, _root) = fixture(None);
        let path = hold(&mut driver, "/usr/bin/true", &[], Mode::Headless);
        let closed = driver.close(false).unwrap();
        assert!(closed.get("data_dir").is_none(), "{closed}");
        assert!(!path.exists());
    }

    #[test]
    fn keep_data_needs_kept_data_of_the_same_mode_and_survives_a_failed_launch() {
        let (mut driver, _root) = fixture(None);
        let nothing = driver
            .launch(launch(json!({"mode": "headless", "keep_data": true})))
            .unwrap_err();
        assert_eq!(nothing.code(), ErrorCode::InvalidArgument);
        let path = hold(&mut driver, "/usr/bin/true", &[], Mode::Headless);
        driver.close(true).unwrap();
        let other = driver
            .launch(launch(json!({"mode": "session", "keep_data": true})))
            .unwrap_err();
        assert_eq!(other.code(), ErrorCode::InvalidArgument);
        assert!(
            other.error.message.contains("headless"),
            "{}",
            other.error.message
        );
        assert!(
            path.is_dir(),
            "a refused launch leaves the kept dir in place"
        );
        let same = driver
            .launch(launch(json!({"mode": "headless", "keep_data": true})))
            .unwrap_err();
        assert_eq!(same.code(), ErrorCode::InvalidConfig);
        assert!(
            path.is_dir(),
            "a launch that fails before starting keeps the kept dir"
        );
    }

    #[test]
    fn a_directory_planted_at_the_kept_host_log_refuses_the_relaunch_by_name() {
        let (mut driver, _root) = fixture(Some("[headless]\nbinary = \"/usr/bin/true\"\n"));
        let path = hold(&mut driver, "/usr/bin/true", &[], Mode::Headless);
        driver.close(true).unwrap();
        let planted = path.join("host.log");
        let _ = std::fs::remove_file(&planted);
        std::fs::create_dir(&planted).unwrap();
        std::fs::write(planted.join("theirs"), "kept").unwrap();
        let error = driver
            .launch(launch(
                json!({"mode": "headless", "keep_data": true, "build": false}),
            ))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::LaunchFailed);
        assert_eq!(error.details["in_the_way"], json!(planted), "{error:?}");
        assert!(
            error.error.message.contains("keep_data"),
            "{}",
            error.error.message
        );
        assert_eq!(
            std::fs::read_to_string(planted.join("theirs")).unwrap(),
            "kept"
        );
        assert!(path.is_dir(), "the refused relaunch keeps the kept dir");
    }

    #[test]
    fn replace_with_keep_data_keeps_the_running_apps_dir() {
        let (mut driver, _root) = fixture(None);
        let path = hold(&mut driver, "/usr/bin/sleep", &["2"], Mode::Headless);
        let mismatch = driver
            .launch(launch(
                json!({"mode": "session", "keep_data": true, "replace": true}),
            ))
            .unwrap_err();
        assert_eq!(mismatch.code(), ErrorCode::InvalidArgument);
        assert!(
            driver.running.is_some(),
            "a refused launch leaves the app running"
        );
        let relaunch = driver
            .launch(launch(
                json!({"mode": "headless", "keep_data": true, "replace": true}),
            ))
            .unwrap_err();
        assert_eq!(relaunch.code(), ErrorCode::InvalidConfig);
        assert!(driver.running.is_none());
        assert!(
            path.join("data").is_dir(),
            "replace kept the closed app's dir"
        );
    }

    #[test]
    fn modifiers_are_refused_for_a_host_older_than_protocol_eight_and_nothing_else_is() {
        let target = Target::Point { x: 1.0, y: 2.0 };
        let click = |modifiers| Request::Click {
            target: target.clone(),
            button: MouseButton::Left,
            count: 1,
            modifiers,
            timeout_ms: 0,
            settle_ms: 0,
        };
        let drag = |modifiers| Request::Drag {
            from: target.clone(),
            to: target.clone(),
            steps: 1,
            button: MouseButton::Left,
            modifiers,
            hold: false,
            timeout_ms: 0,
            settle_ms: 0,
        };
        for request in [click(vec![Modifier::Ctrl]), drag(vec![Modifier::Shift])] {
            let error = refuse_unsupported(&request, MODIFIERS_VERSION - 1).unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unsupported);
            assert!(
                error.error.message.contains("kit-0.7.1-p12")
                    && error.error.message.contains("protocol 7"),
                "{}",
                error.error.message
            );
            assert!(refuse_unsupported(&request, MODIFIERS_VERSION).is_ok());
        }
        // Without modifiers an old host is served exactly as before.
        for request in [click(Vec::new()), drag(Vec::new())] {
            assert!(refuse_unsupported(&request, MODIFIERS_VERSION - 1).is_ok());
        }
    }

    #[test]
    fn a_held_drag_is_refused_for_a_host_before_protocol_fourteen() {
        let target = Target::Point { x: 1.0, y: 2.0 };
        let drag = |hold| Request::Drag {
            from: target.clone(),
            to: target.clone(),
            steps: 1,
            button: MouseButton::Left,
            modifiers: Vec::new(),
            hold,
            timeout_ms: 0,
            settle_ms: 0,
        };
        let on = Request::DragOn {
            to: None,
            steps: 1,
            button: None,
            hold: false,
            timeout_ms: 0,
            settle_ms: 0,
        };
        for request in [drag(true), on] {
            let error = refuse_unsupported(&request, HOLD_VERSION - 1).unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unsupported);
            assert!(
                error.error.message.contains("v0.12.0")
                    && error.error.message.contains("protocol 13"),
                "{}",
                error.error.message
            );
            assert!(refuse_unsupported(&request, HOLD_VERSION).is_ok());
        }
        assert!(refuse_unsupported(&drag(false), HOLD_VERSION - 1).is_ok());
    }

    #[test]
    fn a_right_or_middle_drag_is_refused_for_a_host_before_protocol_nine_and_a_left_one_is_not() {
        let target = Target::Point { x: 1.0, y: 2.0 };
        let drag = |button| Request::Drag {
            from: target.clone(),
            to: target.clone(),
            steps: 1,
            button,
            modifiers: Vec::new(),
            hold: false,
            timeout_ms: 0,
            settle_ms: 0,
        };
        for (button, old) in [(MouseButton::Right, 7), (MouseButton::Middle, 8)] {
            let error = refuse_unsupported(&drag(button), old).unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unsupported);
            assert!(
                error.error.message.contains("`button` on drag")
                    && error.error.message.contains("kit-0.7.1-p15")
                    && error.error.message.contains(&format!("protocol {old}")),
                "{}",
                error.error.message
            );
            assert!(refuse_unsupported(&drag(button), DRAG_BUTTON_VERSION).is_ok());
        }
        assert!(refuse_unsupported(&drag(MouseButton::Left), 7).is_ok());
    }

    #[test]
    fn a_drop_is_refused_for_a_host_before_protocol_ten() {
        let drop = Request::Drop {
            target: Target::Point { x: 1.0, y: 2.0 },
            paths: vec!["/tmp/a".into()],
            cancel: false,
            timeout_ms: 0,
            settle_ms: 0,
        };
        for old in [7, 8, DROP_VERSION - 1] {
            let error = refuse_unsupported(&drop, old).unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unsupported);
            assert!(
                error.error.message.contains("drop")
                    && error.error.message.contains("kit-0.7.1-p17")
                    && error.error.message.contains(&format!("protocol {old}")),
                "{}",
                error.error.message
            );
        }
        assert!(refuse_unsupported(&drop, DROP_VERSION).is_ok());
    }

    #[test]
    fn a_resize_is_refused_for_a_host_before_protocol_eleven() {
        let resize = Request::Resize {
            width: 800.0,
            height: 600.0,
            settle_ms: 0,
        };
        for old in [7, 9, RESIZE_VERSION - 1] {
            let error = refuse_unsupported(&resize, old).unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unsupported);
            assert!(
                error.error.message.contains("resize")
                    && error.error.message.contains("kit-0.7.1-p18")
                    && error.error.message.contains(&format!("protocol {old}")),
                "{}",
                error.error.message
            );
        }
        assert!(refuse_unsupported(&resize, RESIZE_VERSION).is_ok());
    }

    /// A driver rooted at a repository with a worktree; each folder gets its config text.
    /// Returns the driver, the temp dir holding both, the root and the worktree.
    fn worktree_fixture(
        root_config: &str,
        tree_config: &str,
    ) -> (Driver, tempfile::TempDir, PathBuf, PathBuf) {
        let temp = short_temp();
        let base = temp.path().canonicalize().unwrap();
        let (root, tree) = (base.join("root"), base.join("wt"));
        crate::project::tests::repo(&root);
        crate::project::tests::worktree(&root, &tree, "wt");
        std::fs::write(root.join(CONFIG_FILE), root_config).unwrap();
        std::fs::write(tree.join(CONFIG_FILE), tree_config).unwrap();
        let quick = Timeouts {
            socket: Duration::from_millis(300),
            hello: Duration::from_secs(1),
        };
        let driver = Driver::new(root.clone(), base, quick);
        (driver, temp, root, tree)
    }

    fn in_project(dir: &Path, extra: Value) -> LaunchArgs {
        let mut value = json!({"mode": "headless", "project_dir": dir});
        let fields = extra.as_object().unwrap().clone();
        value.as_object_mut().unwrap().extend(fields);
        launch(value)
    }

    #[test]
    fn session_binds_pin_the_config_binds_then_the_args() {
        let host = tempfile::tempdir().unwrap();
        let canonical = host.path().canonicalize().unwrap();
        let (real, fixtures, out, arg) = (
            canonical.join("real"),
            host.path().join("fixtures"),
            host.path().join("out"),
            host.path().join("arg"),
        );
        for dir in [&real, &out, &arg] {
            std::fs::create_dir(dir).unwrap();
        }
        std::os::unix::fs::symlink(&real, &fixtures).unwrap();
        let config = [
            fixtures.display().to_string(),
            format!("{}:rw", out.display()),
        ];
        let binds = session_binds(&config, &[arg.display().to_string()]).unwrap();
        let summary: Vec<_> = binds
            .iter()
            .map(|c| (c.bind.source.clone(), c.bind.dest.clone(), c.bind.writable))
            .collect();
        assert_eq!(
            summary,
            [
                (real.clone(), fixtures.clone(), false),
                (canonical.join("out"), out.clone(), true),
                (canonical.join("arg"), arg.clone(), true),
            ]
        );
        for (checked, source) in binds.iter().zip([&real, &out, &arg]) {
            let meta = std::fs::metadata(source).unwrap();
            assert_eq!(
                (&checked.pin.dest, checked.pin.dev, checked.pin.ino),
                (&checked.bind.dest, meta.dev(), meta.ino()),
                "{}",
                source.display()
            );
        }
    }

    #[test]
    fn a_session_arg_swapped_while_the_old_app_closes_is_refused() {
        if std::env::var_os("GPUI_PILOT_SESSION_TESTS").as_deref() != Some("1".as_ref()) {
            eprintln!(
                "skipped: set GPUI_PILOT_SESSION_TESTS=1 (the session preflight needs bwrap)"
            );
            return;
        }
        let (mut driver, root) = fixture(Some("[session]\nbinary = \"/usr/bin/true\"\n"));
        hold(&mut driver, "/usr/bin/sleep", &["60"], Mode::Session);
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let arg = root.path().join("arg");
        std::os::unix::fs::symlink(&real, &arg).unwrap();
        // The first check passes; then the arg turns into a path the check refuses.
        let swapped = arg.clone();
        driver.after_arg_check = Some(Box::new(move || {
            std::fs::remove_file(&swapped).unwrap();
            std::os::unix::fs::symlink("/run", &swapped).unwrap();
        }));
        let error = driver
            .launch(launch(json!({
                "mode": "session", "replace": true, "args": [arg],
            })))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::LaunchFailed, "{error:?}");
        assert_eq!(error.details["field"], json!("args"));
        let message = &error.error.message;
        assert!(
            message.contains(&arg.display().to_string()) && message.contains("cannot be bound"),
            "{message}"
        );
    }

    #[test]
    fn a_bad_project_dir_fails_before_the_running_app_is_closed() {
        let (mut driver, temp, _root, _tree) = worktree_fixture("", "");
        hold(&mut driver, "/usr/bin/sleep", &["60"], Mode::Headless);
        // An absolute folder holding a config but no worktree reaches the git checks.
        let plain = temp.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        std::fs::write(plain.join(CONFIG_FILE), "").unwrap();
        for dir in [json!("wt"), json!(plain)] {
            let error = driver
                .launch(launch(
                    json!({"mode": "headless", "replace": true, "project_dir": dir}),
                ))
                .unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidArgument, "{dir}");
            assert_eq!(error.details["field"], json!("project_dir"));
            assert!(driver.running.is_some(), "the running app was left alone");
        }
    }

    #[test]
    fn the_config_and_build_come_from_the_project_dir() {
        let (mut driver, _temp, root, tree) = worktree_fixture(
            "[headless]\nbuild = [\"sh\", \"-c\", \"echo root; exit 1\"]\nbinary = \"/usr/bin/true\"\n",
            "[headless]\nbuild = [\"sh\", \"-c\", \"touch built; echo worktree; exit 1\"]\nbinary = \"/usr/bin/true\"\n",
        );
        let error = driver.launch(in_project(&tree, json!({}))).unwrap_err();
        assert_eq!(error.code(), ErrorCode::BuildFailed);
        assert_eq!(error.details["log_tail"], json!("worktree"));
        assert!(
            tree.join("built").is_file(),
            "the build ran in the worktree"
        );
        assert!(!root.join("built").exists());
    }

    #[test]
    fn the_binary_is_resolved_against_the_project_dir() {
        use std::os::unix::fs::PermissionsExt;
        let (mut driver, _temp, root, tree) =
            worktree_fixture("", "[headless]\nbinary = \"app.sh\"\n");
        for dir in [&root, &tree] {
            let app = dir.join("app.sh");
            std::fs::write(&app, "#!/bin/sh\n/usr/bin/touch \"$0.ran\"\n").unwrap();
            std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let error = driver
            .launch(in_project(&tree, json!({"build": false})))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::LaunchFailed);
        assert!(
            tree.join("app.sh.ran").is_file(),
            "the worktree's binary ran"
        );
        assert!(!root.join("app.sh.ran").exists());
    }

    #[test]
    fn keep_data_from_another_project_dir_is_refused_and_keeps_the_data() {
        let (mut driver, _temp, root, tree) = worktree_fixture("", "");
        let path = hold(&mut driver, "/usr/bin/true", &[], Mode::Headless);
        driver.close(true).unwrap();
        let other = driver
            .launch(in_project(&tree, json!({"keep_data": true})))
            .unwrap_err();
        assert_eq!(other.code(), ErrorCode::InvalidArgument);
        assert!(
            other.error.message.contains(root.to_str().unwrap()),
            "{}",
            other.error.message
        );
        assert!(path.join("data").is_dir(), "the kept data is intact");
        let same = driver
            .launch(launch(json!({"mode": "headless", "keep_data": true})))
            .unwrap_err();
        assert_eq!(
            same.code(),
            ErrorCode::InvalidConfig,
            "the root's data fits"
        );
        assert!(path.join("data").is_dir());
        // With replace, the running app's project dir is the one compared.
        hold_in(
            &mut driver,
            "/usr/bin/sleep",
            &["60"],
            Mode::Headless,
            tree,
            |_| {},
        );
        let replaced = driver
            .launch(launch(
                json!({"mode": "headless", "keep_data": true, "replace": true}),
            ))
            .unwrap_err();
        assert_eq!(replaced.code(), ErrorCode::InvalidArgument);
        assert!(
            driver.running.is_some(),
            "a refused launch leaves the app running"
        );
    }

    /// A fake host answering picks and screenshots (writing a stand-in PNG), reporting each
    /// request on `seen`; it stops at anything else.
    fn answering_host(
        seen: std::sync::mpsc::Sender<Request>,
    ) -> impl FnOnce(std::os::unix::net::UnixStream) + Send + 'static {
        use gpui_pilot_protocol::{BackendFrame, ClientFrame, read_line, write_line};
        move |stream| {
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            while let Ok(Some(frame)) = read_line::<ClientFrame>(&mut reader) {
                let reply = match frame.request.clone() {
                    Request::PickFile { .. } => Reply::PickFile {
                        answered: Answered::Open,
                        prompt: None,
                        settled: true,
                    },
                    Request::Screenshot { path, .. } => {
                        std::fs::write(path, PNG_SIGNATURE).unwrap();
                        Reply::Screenshot {
                            w: 1,
                            h: 1,
                            scale: 1.0,
                        }
                    }
                    _ => return,
                };
                seen.send(frame.request).unwrap();
                let outcome = Outcome::Ok(reply);
                write_line(&mut writer, &BackendFrame::new(frame.id, outcome)).unwrap();
            }
        }
    }

    /// A fake host answering one screenshot of `w` by `h` by running `write` on its path.
    fn shot_host(
        w: u32,
        h: u32,
        write: impl FnOnce(&Path) + Send + 'static,
    ) -> impl FnOnce(std::os::unix::net::UnixStream) + Send + 'static {
        use gpui_pilot_protocol::{BackendFrame, ClientFrame, read_line, write_line};
        move |stream| {
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let Ok(Some(frame)) = read_line::<ClientFrame>(&mut reader) else {
                return;
            };
            let Request::Screenshot { path, .. } = &frame.request else {
                return;
            };
            write(path);
            let reply = Reply::Screenshot { w, h, scale: 1.0 };
            let outcome = Outcome::Ok(reply);
            write_line(&mut writer, &BackendFrame::new(frame.id, outcome)).unwrap();
        }
    }

    fn shoot(
        driver: &mut Driver,
        host: impl FnOnce(std::os::unix::net::UnixStream) + Send + 'static,
    ) -> Result<(Value, Vec<u8>), ToolError> {
        let project = driver.base().to_path_buf();
        hold_in(
            driver,
            "/usr/bin/sleep",
            &["60"],
            Mode::Headless,
            project,
            host,
        );
        let args = ScreenshotArgs {
            target: None,
            save_to: None,
        };
        driver.screenshot(args)
    }

    #[test]
    fn a_shot_swapped_for_a_link_returns_no_foreign_bytes() {
        let (mut driver, root) = fixture(None);
        let marker = root.path().join("marker");
        std::fs::write(&marker, b"\x89PNG\r\n\x1a\nFOREIGN").unwrap();
        let host = shot_host(1, 1, move |path| {
            std::fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink(&marker, path).unwrap();
        });
        match shoot(&mut driver, host) {
            Ok((_, png)) => assert!(!png.windows(7).any(|w| w == b"FOREIGN")),
            Err(error) => assert_eq!(error.code(), ErrorCode::Internal),
        }
    }

    #[test]
    fn a_shot_that_is_not_a_png_is_internal() {
        let (mut driver, _root) = fixture(None);
        let host = shot_host(1, 1, |path| std::fs::write(path, b"not a png").unwrap());
        let Err(error) = shoot(&mut driver, host) else {
            panic!("a shot was returned");
        };
        assert_eq!(error.code(), ErrorCode::Internal, "{}", error.error.message);
    }

    #[test]
    fn a_shot_with_overflowing_dimensions_is_internal() {
        let (mut driver, _root) = fixture(None);
        let host = shot_host(u32::MAX, u32::MAX, |path| {
            std::fs::write(path, b"x").unwrap()
        });
        let Err(error) = shoot(&mut driver, host) else {
            panic!("a shot was returned");
        };
        assert_eq!(error.code(), ErrorCode::Internal, "{}", error.error.message);
    }

    #[test]
    fn a_shot_past_its_pixel_bound_is_internal() {
        let (mut driver, _root) = fixture(None);
        let host = shot_host(1, 1, |path| {
            let mut big = PNG_SIGNATURE.to_vec();
            big.resize(2 << 20, 0);
            std::fs::write(path, big).unwrap();
        });
        let Err(error) = shoot(&mut driver, host) else {
            panic!("a shot was returned");
        };
        assert_eq!(error.code(), ErrorCode::Internal, "{}", error.error.message);
    }

    #[test]
    fn relative_pick_and_save_paths_resolve_against_the_running_project_dir() {
        let (mut driver, _temp, root, tree) = worktree_fixture("", "");
        let (seen, requests) = std::sync::mpsc::channel();
        let host = answering_host(seen);
        let project = tree.clone();
        hold_in(
            &mut driver,
            "/usr/bin/sleep",
            &["60"],
            Mode::Headless,
            project,
            host,
        );
        assert_eq!(driver.base(), tree);
        let pick = Request::PickFile {
            answer: PickAnswer::Paths(vec!["in.txt".into(), "/abs/b.txt".into()]),
            settle_ms: 0,
            timeout_ms: Some(0),
        };
        driver.pick_file(pick).unwrap();
        let Request::PickFile {
            answer: PickAnswer::Paths(paths),
            ..
        } = requests.recv().unwrap()
        else {
            panic!("not a pick");
        };
        assert_eq!(paths, [tree.join("in.txt"), PathBuf::from("/abs/b.txt")]);
        let shot = ScreenshotArgs {
            target: None,
            save_to: Some("shot.png".into()),
        };
        let (result, _) = driver.screenshot(shot).unwrap();
        assert_eq!(result["saved_to"], json!(tree.join("shot.png")));
        assert!(tree.join("shot.png").is_file());
        driver.close(false).unwrap();
        assert_eq!(driver.base(), root, "a closed app no longer sets the base");
    }

    #[test]
    fn a_crashed_app_no_longer_sets_the_base() {
        let (mut driver, _temp, root, tree) = worktree_fixture("", "");
        hold_in(
            &mut driver,
            "/usr/bin/true",
            &[],
            Mode::Headless,
            tree,
            |_| {},
        );
        let key = Request::Key {
            keys: "escape".into(),
            settle_ms: 0,
            phase: None,
        };
        let crashed = driver.call(key, Duration::ZERO).unwrap_err();
        assert_eq!(crashed.code(), ErrorCode::AppCrashed);
        assert_eq!(driver.base(), root);
    }

    #[test]
    fn held_keys_are_refused_for_a_host_before_protocol_fifteen() {
        let key = |phase| Request::Key {
            keys: "shift".into(),
            settle_ms: 0,
            phase,
        };
        for phase in [KeyPhase::Down, KeyPhase::Up] {
            let error = refuse_unsupported(&key(Some(phase)), KEY_HOLD_VERSION - 1).unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unsupported);
            assert!(
                error.error.message.contains("v0.13.0")
                    && error.error.message.contains("protocol 14"),
                "{}",
                error.error.message
            );
            assert!(refuse_unsupported(&key(Some(phase)), KEY_HOLD_VERSION).is_ok());
        }
        assert!(refuse_unsupported(&key(None), MIN_HOST_VERSION).is_ok());
    }

    #[test]
    fn compose_is_refused_for_a_host_before_protocol_sixteen() {
        let compose = Request::Compose {
            text: Some("ni".into()),
            end: None,
            target: None,
            timeout_ms: 0,
            settle_ms: 0,
        };
        let error = refuse_unsupported(&compose, COMPOSE_VERSION - 1).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Unsupported);
        assert!(
            error.error.message.contains("v0.14.0") && error.error.message.contains("protocol 15"),
            "{}",
            error.error.message
        );
        assert!(refuse_unsupported(&compose, COMPOSE_VERSION).is_ok());
    }

    #[test]
    fn an_old_hosts_idle_deactivate_refusal_names_the_fixed_host() {
        let compose = |text: Option<&str>, end| Request::Compose {
            text: text.map(str::to_owned),
            end,
            target: None,
            timeout_ms: 0,
            settle_ms: 0,
        };
        let refusal = || {
            ToolError::new(
                ErrorCode::InvalidArgument,
                "nothing is composing; start one with text",
            )
        };
        let deactivate = compose(None, Some(ComposeEnd::Deactivate));
        let error = name_idle_deactivate_host(&deactivate, refusal());
        assert_eq!(error.code(), ErrorCode::Unsupported);
        assert!(
            error.error.message.contains("v0.14.2"),
            "{}",
            error.error.message
        );
        for other in [
            compose(None, Some(ComposeEnd::Cancel)),
            compose(None, Some(ComposeEnd::Commit)),
        ] {
            let kept = name_idle_deactivate_host(&other, refusal());
            assert_eq!(kept.code(), ErrorCode::InvalidArgument);
        }
        let unrelated = ToolError::new(ErrorCode::InvalidArgument, "deactivate left the window");
        let kept = name_idle_deactivate_host(&deactivate, unrelated);
        assert_eq!(kept.code(), ErrorCode::InvalidArgument);
    }

    /// An idle deactivate request, the only one an old host refuses as nothing composing.
    fn idle_deactivate() -> Request {
        Request::Compose {
            text: None,
            end: Some(ComposeEnd::Deactivate),
            target: None,
            timeout_ms: 0,
            settle_ms: 0,
        }
    }

    #[test]
    fn the_old_refusal_under_another_code_passes_through() {
        for code in [
            ErrorCode::Internal,
            ErrorCode::Unsupported,
            ErrorCode::Timeout,
        ] {
            let error = ToolError::new(code, OLD_IDLE_DEACTIVATE);
            let kept = name_idle_deactivate_host(&idle_deactivate(), error);
            assert_eq!(kept.code(), code);
            assert_eq!(kept.error.message, OLD_IDLE_DEACTIVATE);
        }
    }

    #[test]
    fn a_deactivate_with_text_is_never_rewritten() {
        let with_text = Request::Compose {
            text: Some("ni".into()),
            end: Some(ComposeEnd::Deactivate),
            target: None,
            timeout_ms: 0,
            settle_ms: 0,
        };
        let error = ToolError::new(ErrorCode::InvalidArgument, OLD_IDLE_DEACTIVATE);
        let kept = name_idle_deactivate_host(&with_text, error);
        assert_eq!(kept.code(), ErrorCode::InvalidArgument);
        assert_eq!(kept.error.message, OLD_IDLE_DEACTIVATE);
    }

    #[test]
    fn a_message_that_only_contains_the_old_refusal_is_kept() {
        for message in [
            format!("{OLD_IDLE_DEACTIVATE} first"),
            format!("after 100 ms: {OLD_IDLE_DEACTIVATE}"),
        ] {
            let error = ToolError::new(ErrorCode::InvalidArgument, message.clone());
            let kept = name_idle_deactivate_host(&idle_deactivate(), error);
            assert_eq!(kept.code(), ErrorCode::InvalidArgument);
            assert_eq!(kept.error.message, message);
        }
    }

    /// A fake host answering every `compose` with its own text as the open preedit; a text
    /// starting `pw` reads as typed into a masked input, so no `marked` comes back.
    fn echoing_compose_host() -> impl FnOnce(std::os::unix::net::UnixStream) + Send + 'static {
        use gpui_pilot_protocol::{BackendFrame, ClientFrame, read_line, write_line};
        move |stream| {
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            while let Ok(Some(frame)) = read_line::<ClientFrame>(&mut reader) {
                let Request::Compose { text, .. } = frame.request else {
                    return;
                };
                let masked = text.as_deref().is_some_and(|t| t.starts_with("pw"));
                let reply = Reply::Compose {
                    composing: true,
                    marked: if masked { None } else { text },
                    masked,
                    active: true,
                    settled: true,
                };
                write_line(
                    &mut writer,
                    &BackendFrame::new(frame.id, Outcome::Ok(reply)),
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn compose_bounds_its_marked_text_and_remembers_a_redacted_one() {
        let (mut driver, _root) = fixture(None);
        let project = driver.root.clone();
        hold_in(
            &mut driver,
            "/usr/bin/sleep",
            &["60"],
            Mode::Headless,
            project,
            echoing_compose_host(),
        );
        let compose = |value: Value| serde_json::from_value::<ComposeArgs>(value).unwrap();
        let long = driver
            .compose(compose(json!({"text": "a".repeat(2500)})))
            .unwrap();
        assert_eq!(long["marked_chars"], json!(2500));
        assert_eq!(long["marked"].as_str().unwrap().chars().count(), 801);
        assert!(driver.secrets().is_empty());
        let secret = driver
            .compose(compose(json!({"text": "hunter22", "redact": true})))
            .unwrap();
        assert_eq!(secret["redacted"], json!("<redacted 8 chars>"));
        assert_eq!(secret["marked"], json!("<redacted 8 chars>"));
        assert_eq!(driver.secrets(), ["hunter22".to_string()]);
        driver.close(false).unwrap();
    }

    #[test]
    fn a_masked_compose_is_redacted_and_remembered_without_redact() {
        let (mut driver, _root) = fixture(None);
        let project = driver.root.clone();
        hold_in(
            &mut driver,
            "/usr/bin/sleep",
            &["60"],
            Mode::Headless,
            project,
            echoing_compose_host(),
        );
        let compose = |value: Value| serde_json::from_value::<ComposeArgs>(value).unwrap();
        let plain = driver
            .compose(compose(json!({"text": "plainword"})))
            .unwrap();
        assert!(plain.get("redacted").is_none(), "{plain}");
        assert!(
            driver.secrets().is_empty(),
            "an unmasked, unredacted text is forgotten"
        );
        let masked = driver
            .compose(compose(json!({"text": "pwsecret"})))
            .unwrap();
        assert_eq!(masked["masked"], json!(true), "{masked}");
        assert_eq!(masked["redacted"], json!("<redacted 8 chars>"), "{masked}");
        assert!(masked.get("marked").is_none(), "{masked}");
        let mut later = json!({"name": "pwsecret"});
        crate::redact::scrub_value(&mut later, driver.secrets());
        assert_eq!(
            later["name"],
            json!("<redacted 8 chars>"),
            "a later reply is scrubbed"
        );
        driver.close(false).unwrap();
    }

    /// A fake host answering the first `type` piece and failing the second, as an input that
    /// stopped taking keys partway through a long text would.
    fn failing_second_type_host() -> impl FnOnce(std::os::unix::net::UnixStream) + Send + 'static {
        use gpui_pilot_protocol::{BackendFrame, ClientFrame, read_line, write_line};
        move |stream| {
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let mut pieces = 0;
            while let Ok(Some(frame)) = read_line::<ClientFrame>(&mut reader) {
                let Request::Type { .. } = frame.request else {
                    return;
                };
                pieces += 1;
                let outcome = if pieces == 1 {
                    Outcome::Ok(Reply::Type {
                        settled: true,
                        masked: false,
                    })
                } else {
                    Outcome::Err(PilotError::new(ErrorCode::Internal, "the input went away"))
                };
                write_line(&mut writer, &BackendFrame::new(frame.id, outcome)).unwrap();
            }
        }
    }

    #[test]
    fn a_long_session_type_goes_out_in_chunks_and_reports_what_was_typed() {
        let (mut driver, _root) = fixture(None);
        let project = driver.root.clone();
        hold_in(
            &mut driver,
            "/usr/bin/sleep",
            &["60"],
            Mode::Session,
            project,
            failing_second_type_host(),
        );
        let text = "x".repeat(100);
        let args = serde_json::from_value::<TypeArgs>(json!({"text": text})).unwrap();
        let error = driver.type_text(args).unwrap_err();
        assert_eq!(error.details["typed"], json!(40), "{error:?}");
        driver.close(false).unwrap();
    }

    #[test]
    fn a_failed_chunked_type_remembers_the_prefixes_it_sent() {
        let (mut driver, _root) = fixture(None);
        let project = driver.root.clone();
        hold_in(
            &mut driver,
            "/usr/bin/sleep",
            &["60"],
            Mode::Headless,
            project,
            failing_second_type_host(),
        );
        let text: String = "abcdæøå".chars().cycle().take(100).collect();
        let args = serde_json::from_value::<TypeArgs>(json!({"text": text})).unwrap();
        let error = driver.type_text(args).unwrap_err();
        assert_eq!(error.details["typed"], json!(40), "{error:?}");
        // The app may echo what reached it: the answered piece and any part of the failing one.
        for sent in [40, 55, 80] {
            let prefix: String = text.chars().take(sent).collect();
            let mut later = json!({"value": prefix});
            crate::redact::scrub_value(&mut later, driver.secrets());
            assert_eq!(
                later["value"],
                json!(format!("<redacted {sent} chars>")),
                "{:?}",
                driver.secrets()
            );
        }
        driver.close(false).unwrap();
    }

    /// A fake host recording every frame it reads as raw JSON on `seen`. It answers `type` and
    /// `key` in turn from `answers` (true: success, false: an `Internal` failure) and stops at
    /// anything else or when the answers run out.
    fn recording_host(
        seen: std::sync::mpsc::Sender<Value>,
        answers: Vec<bool>,
    ) -> impl FnOnce(std::os::unix::net::UnixStream) + Send + 'static {
        use gpui_pilot_protocol::{BackendFrame, ClientFrame, write_line};
        use std::io::BufRead;
        move |stream| {
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let mut answers = answers.into_iter();
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
                let frame: ClientFrame = serde_json::from_str(&line).unwrap();
                seen.send(serde_json::from_str(&line).unwrap()).unwrap();
                line.clear();
                let Some(ok) = answers.next() else { return };
                let reply = match frame.request {
                    Request::Type { .. } => Reply::Type {
                        settled: true,
                        masked: false,
                    },
                    Request::Key { .. } => Reply::Key {
                        settled: true,
                        held: Vec::new(),
                    },
                    _ => return,
                };
                let outcome = if ok {
                    Outcome::Ok(reply)
                } else {
                    Outcome::Err(PilotError::new(ErrorCode::Internal, "refused"))
                };
                write_line(&mut writer, &BackendFrame::new(frame.id, outcome)).unwrap();
            }
        }
    }

    /// Types `text` (with `target` and a 300 ms settle) into a recording host answering
    /// `answers`, in `mode`; the outcome, the frames' requests and the remembered secrets.
    fn record_type(
        mode: Mode,
        text: &str,
        answers: Vec<bool>,
    ) -> (Result<Value, ToolError>, Vec<Value>, Vec<String>) {
        let (mut driver, _root) = fixture(None);
        let project = driver.root.clone();
        let (seen, frames) = std::sync::mpsc::channel();
        let host = recording_host(seen, answers);
        hold_in(&mut driver, "/usr/bin/sleep", &["60"], mode, project, host);
        let args = serde_json::from_value::<TypeArgs>(json!({
            "text": text,
            "target": {"id": ["line"]},
            "settle_ms": 300,
        }))
        .unwrap();
        let outcome = driver.type_text(args);
        let secrets = driver.secrets().to_vec();
        driver.close(false).unwrap();
        let requests = frames
            .try_iter()
            .map(|frame: Value| frame["request"].clone())
            .filter(|request| request["op"] != json!("close"))
            .collect();
        (outcome, requests, secrets)
    }

    #[test]
    fn a_headless_line_break_goes_out_as_enter_presses_between_type_requests() {
        let (outcome, requests, _) = record_type(Mode::Headless, "ab\n\ncd", vec![true; 3]);
        assert_eq!(outcome.unwrap(), json!({"settled": true}));
        let ops: Vec<&Value> = requests.iter().map(|r| &r["op"]).collect();
        assert_eq!(ops, [&json!("type"), &json!("key"), &json!("type")]);
        assert_eq!(requests[0]["text"], json!("ab"));
        assert_eq!(requests[0]["target"], json!({"id": ["line"]}));
        assert_eq!(requests[0]["settle_ms"], json!(0));
        assert_eq!(
            requests[1],
            json!({"op": "key", "keys": "enter enter", "settle_ms": 0}),
            "a key step carries no phase"
        );
        assert_eq!(requests[2]["text"], json!("cd"));
        assert!(
            requests[2].get("target").is_none_or(Value::is_null),
            "{requests:?}"
        );
        assert_eq!(requests[2]["settle_ms"], json!(300));
    }

    #[test]
    fn a_text_without_a_line_break_goes_out_as_one_type_request_as_before() {
        let (outcome, requests, _) = record_type(Mode::Headless, "abc", vec![true]);
        outcome.unwrap();
        let args = json!({"text": "abc", "target": {"id": ["line"]}, "settle_ms": 300});
        let plain = serde_json::from_value::<TypeArgs>(args).unwrap().request();
        let expected = serde_json::to_value(plain).unwrap();
        assert_eq!(requests, [expected]);
    }

    #[test]
    fn a_refused_leading_empty_type_presses_no_enter() {
        let (outcome, requests, _) = record_type(Mode::Headless, "\nsecret", vec![false]);
        let error = outcome.unwrap_err();
        assert_eq!(error.details["typed"], json!(0), "{error:?}");
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert_eq!(requests[0]["op"], json!("type"));
        assert_eq!(requests[0]["text"], json!(""));
        assert_eq!(requests[0]["target"], json!({"id": ["line"]}));
    }

    #[test]
    fn a_failed_enter_reports_what_was_typed_and_keeps_every_form_secret() {
        let text = "pass\r\nword";
        let (outcome, requests, secrets) = record_type(Mode::Headless, text, vec![true, false]);
        let error = outcome.unwrap_err();
        assert_eq!(error.details["typed"], json!(4), "{error:?}");
        assert_eq!(requests.len(), 2, "{requests:?}");
        for held in ["pass", "pass\r", "pass\r\n", "word", "password", text] {
            let mut later = json!({"value": held});
            crate::redact::scrub_value(&mut later, &secrets);
            assert_ne!(later["value"], json!(held), "{held:?} in {secrets:?}");
        }
    }

    #[test]
    fn a_session_line_break_goes_out_unsplit() {
        let (outcome, requests, _) = record_type(Mode::Session, "a\nb", vec![true]);
        outcome.unwrap();
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert_eq!(requests[0]["text"], json!("a\nb"));
    }
}

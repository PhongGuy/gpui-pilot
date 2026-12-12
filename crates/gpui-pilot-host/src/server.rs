//! The app opt-in contract and `run`: connect to the server's socket, take the `Hello`
//! handshake, launch the app on a `PilotPlatform`, and answer requests until `Close` or
//! end of stream.

use std::{
    borrow::Cow, cell::Cell, io::BufReader, os::unix::net::UnixStream, path::PathBuf,
    process::ExitCode, rc::Rc, sync::Arc, time::Duration,
};

use futures::{StreamExt as _, channel::mpsc};
use gpui_kit::{
    AnyWindowHandle, App, Application, AssetSource, Pixels, SharedString, Size, Task,
    WindowAppearance, px, size,
};
use gpui_pilot_protocol::{
    Appearance, BackendFrame, ClientFrame, ErrorCode, LaunchParams, Outcome, PROTOCOL_VERSION,
    PilotError, REFRESH_RATES_HZ, Reply, Request, WindowInfo, read_line, read_line_lenient,
    write_line,
};

use crate::{Pilot, PilotPlatform, settle::settle};

/// What an app provides to be piloted: its assets, its global setup, and its main window.
/// GPUI opens windows asynchronously, so `open` returns the window's open task.
pub trait PilotApp: 'static {
    fn assets(&self) -> Option<Arc<dyn AssetSource>>;
    fn init(&self, cx: &mut App);
    /// Opens the main window first; the host awaits the task before answering `Hello`. An
    /// `Err`, or a handle to a window that is not open, answers it with `LaunchFailed` and
    /// exits 1. The handle is checked once at launch; later requests drive the first open window.
    fn open(&self, launch: Launch, cx: &mut App) -> Task<anyhow::Result<AnyWindowHandle>>;
}

/// The launch parameters an app's `open` takes by value, built from the server's `Hello`.
#[derive(Clone)]
#[non_exhaustive]
pub struct Launch {
    pub data_dir: PathBuf,
    pub size: Size<Pixels>,
    pub scale: f32,
    pub args: Vec<String>,
    /// The data dir is one a previous launch kept; the app should keep its own saved state.
    pub reused: bool,
}

/// Lets a shared asset source be handed to `Application::with_assets`, which wants a value.
struct SharedAssets(Arc<dyn AssetSource>);

impl AssetSource for SharedAssets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        self.0.load(path)
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        self.0.list(path)
    }
}

const BAD_SETUP: u8 = 2;
const VERSION_MISMATCH: u8 = 3;
const LAUNCH_FAILED: u8 = 1;

/// Runs `app` under the pilot until the server closes it; the exit code says how it ended.
/// Call it first thing in `main`: it rewrites the D-Bus addresses, which is only sound while
/// the process has one thread, and exits 2 otherwise. Exits 2 without a socket or a `Hello` or
/// on a rate outside `REFRESH_RATES_HZ`, 3 on a protocol mismatch, 1 if `open` fails or
/// resolves to no open window. Once the app has run, the process ends inside `run` without
/// running exit-time destructors.
pub fn run(app: impl PilotApp) -> ExitCode {
    if let Err(error) = isolate_from_buses() {
        eprintln!("gpui-pilot: {error}");
        return ExitCode::from(BAD_SETUP);
    }
    let Some(path) = std::env::var_os("GPUI_PILOT_SOCKET") else {
        eprintln!("gpui-pilot: GPUI_PILOT_SOCKET is not set; start this binary from the pilot");
        return ExitCode::from(BAD_SETUP);
    };
    let (mut writer, mut reader) = match connect(&path) {
        Ok(ends) => ends,
        Err(error) => {
            eprintln!("gpui-pilot: connecting to {}: {error}", path.display());
            return ExitCode::from(BAD_SETUP);
        }
    };
    let (id, launch) = match handshake(&mut reader) {
        Ok(hello) => hello,
        Err((id, error, code)) => {
            write_line(&mut writer, &BackendFrame::new(id, Outcome::Err(error))).ok();
            return ExitCode::from(code);
        }
    };

    let platform = PilotPlatform::new(
        size(px(launch.width), px(launch.height)),
        launch.scale,
        launch.refresh_hz,
    );
    platform.set_settle_horizon(Duration::from_millis(launch.settle_horizon_ms));
    platform.set_appearance(window_appearance(launch.appearance));
    let window = WindowInfo::new(launch.width, launch.height, launch.scale);
    let settle_ms = launch.settle_ms;
    let launch = Launch {
        data_dir: launch.data_dir,
        size: size(px(launch.width), px(launch.height)),
        scale: launch.scale,
        args: launch.args,
        reused: launch.reused,
    };
    let mut application = Application::with_platform(platform.clone());
    if let Some(assets) = app.assets() {
        application = application.with_assets(SharedAssets(assets));
    }
    let exit = Rc::new(Cell::new(0));
    let exit_code = exit.clone();
    application.run(move |cx| {
        app.init(cx);
        let opened = app.open(launch, cx);
        let hello = PendingHello {
            id,
            window,
            settle_ms,
            opened,
            exit: exit_code,
        };
        serve(platform, reader, writer, hello, cx);
    });
    exit_now(exit.get())
}

/// Ends the process with `code` once stdout and stderr are flushed, running no exit-time
/// destructors or atexit handlers: the GPU driver's threads (lavapipe compiling shaders) can
/// outlive the app, and libc's `exit` tearing down their libraries under them corrupts the heap.
fn exit_now(code: u8) -> ! {
    use std::io::Write as _;
    std::io::stdout().flush().ok();
    std::io::stderr().flush().ok();
    // SAFETY: `_exit` only ends the process; every reply was written to the socket unbuffered.
    unsafe { libc::_exit(code.into()) }
}

/// Points both D-Bus addresses at nothing, so code no platform override reaches (the GPU
/// driver, the kit's portal queries) fails fast instead of touching the user's buses. The platform overrides stay the guard
/// for GPUI's own bus calls, pinned by the in-process tests.
fn isolate_from_buses() -> Result<(), String> {
    single_threaded()?;
    // SAFETY: the process has a single thread, so nothing reads the environment concurrently.
    unsafe {
        std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", NO_BUS);
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", NO_BUS);
    }
    Ok(())
}

/// A socket path that cannot exist, so a connect fails at once.
const NO_BUS: &str = "unix:path=/nonexistent/gpui-pilot-no-bus";

/// Errs unless the calling thread is the only one, read from `/proc/self/status`.
fn single_threaded() -> Result<(), String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|error| format!("reading /proc/self/status: {error}"))?;
    let threads = status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .map(str::trim);
    match threads {
        Some("1") => Ok(()),
        other => Err(format!(
            "the process already has {} threads; call run first thing in main",
            other.unwrap_or("an unknown number of")
        )),
    }
}

fn connect(path: &std::ffi::OsStr) -> std::io::Result<(UnixStream, BufReader<UnixStream>)> {
    let stream = UnixStream::connect(path)?;
    let reader = BufReader::new(stream.try_clone()?);
    Ok((stream, reader))
}

/// Reads the first frame, which must be a `Hello` at this protocol version. A failure carries
/// the id to answer, the error, and the exit code.
fn handshake(
    reader: &mut BufReader<UnixStream>,
) -> Result<(u64, LaunchParams), (u64, PilotError, u8)> {
    let internal =
        |id, message: String| (id, PilotError::new(ErrorCode::Internal, message), BAD_SETUP);
    let frame: ClientFrame = match read_line(reader) {
        Ok(Some(frame)) => frame,
        Ok(None) => return Err(internal(0, "the stream ended before hello".into())),
        Err(error) => return Err(internal(0, format!("reading hello: {error}"))),
    };
    match frame.request {
        // A rate outside the measured set never reaches the platform, so no period is zero.
        Request::Hello { version, launch }
            if version == PROTOCOL_VERSION && !REFRESH_RATES_HZ.contains(&launch.refresh_hz) =>
        {
            Err((
                frame.id,
                PilotError::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "refresh_hz {} is not one of {REFRESH_RATES_HZ:?}",
                        launch.refresh_hz
                    ),
                ),
                BAD_SETUP,
            ))
        }
        Request::Hello { version, launch } if version == PROTOCOL_VERSION => Ok((frame.id, launch)),
        Request::Hello { version, .. } => Err((
            frame.id,
            PilotError::new(
                ErrorCode::ProtocolMismatch,
                format!("the server speaks version {version}, this host speaks {PROTOCOL_VERSION}"),
            ),
            VERSION_MISMATCH,
        )),
        _ => Err(internal(frame.id, "the first request must be hello".into())),
    }
}

/// The `Hello` still to answer: its id, the reply's window, the settle budget, the app's
/// open task, and the exit code a failed open sets.
struct PendingHello {
    id: u64,
    window: WindowInfo,
    settle_ms: u64,
    opened: Task<anyhow::Result<AnyWindowHandle>>,
    exit: Rc<Cell<u8>>,
}

/// Answers the `Hello` once the app's open task resolves and its window settles (within
/// `settle_ms`), or with `LaunchFailed` and exit 1 when the open fails; then feeds frames
/// from a reader thread to a foreground task that answers them in order. The app quits on
/// `Close`, on a `CloseWindow` that closed, when the app itself quit during a request (after
/// that reply), at end of stream, or when a reply cannot be written.
fn serve(
    platform: Rc<PilotPlatform>,
    mut reader: BufReader<UnixStream>,
    mut writer: UnixStream,
    hello: PendingHello,
    cx: &mut App,
) {
    let PendingHello {
        id: hello_id,
        window,
        settle_ms,
        opened,
        exit,
    } = hello;
    let (frames, mut incoming) = mpsc::unbounded::<ClientFrame>();
    let mut rejects = writer.try_clone().ok();
    std::thread::spawn(move || {
        // A frame this host cannot parse (a request from a newer server) is answered with an
        // error and skipped, so one unknown request does not end the session.
        while let Ok(Some(read)) = read_line_lenient::<ClientFrame>(&mut reader) {
            match read {
                Ok(frame) => {
                    if frames.unbounded_send(frame).is_err() {
                        break;
                    }
                }
                Err(bad) => {
                    let error = PilotError::new(
                        ErrorCode::InvalidArgument,
                        format!(
                            "this host (protocol {PROTOCOL_VERSION}) cannot read the request: {}; \
                             it may need a newer host",
                            bad.message
                        ),
                    );
                    let reply = BackendFrame::new(bad.id.unwrap_or(0), Outcome::Err(error));
                    if rejects
                        .as_mut()
                        .is_none_or(|out| write_line(out, &reply).is_err())
                    {
                        break;
                    }
                }
            }
        }
    });
    cx.spawn(async move |cx| {
        // The app's window exists only once its open task resolves; a failed open or a handle
        // to no open window answers the Hello with LaunchFailed and ends the host with exit 1.
        let main = match opened.await {
            Ok(handle) => platform
                .window_for(handle)
                .ok_or_else(|| anyhow::anyhow!("open resolved to a window that is not open")),
            Err(error) => Err(error),
        };
        let main = match main {
            Ok(main) => main,
            Err(error) => {
                let error = PilotError::new(ErrorCode::LaunchFailed, format!("{error:#}"));
                write_line(
                    &mut writer,
                    &BackendFrame::new(hello_id, Outcome::Err(error)),
                )
                .ok();
                exit.set(LAUNCH_FAILED);
                cx.update(|cx| cx.quit());
                return;
            }
        };
        // Settling first means the agent's first request sees the loaded window rather than
        // racing the app's own loading.
        let budget = Duration::from_millis(settle_ms);
        let settled = settle(&platform, &main, cx, budget).await.settled;
        let hello = Reply::Hello {
            version: PROTOCOL_VERSION,
            pid: std::process::id(),
            window,
            settled,
            refresh_mhz: platform.refresh_hz() * 1000,
        };
        if write_line(
            &mut writer,
            &BackendFrame::new(hello_id, Outcome::Ok(hello)),
        )
        .is_err()
        {
            cx.update(|cx| cx.quit());
            return;
        }
        let pilot = Pilot::new(platform.clone());
        while let Some(frame) = incoming.next().await {
            let closing = matches!(frame.request, Request::Close);
            platform.begin_request();
            let outcome = match frame.request {
                Request::Close => Outcome::Ok(Reply::Closed),
                Request::Hello { .. } => Outcome::Err(PilotError::new(
                    ErrorCode::Internal,
                    "hello was already answered",
                )),
                request => pilot.handle(request, cx).await,
            };
            let window_closed = matches!(
                outcome,
                Outcome::Ok(Reply::CloseWindow { closed: true, .. })
            );
            let written = write_line(&mut writer, &BackendFrame::new(frame.id, outcome));
            // A quit the app asked for during the request ends the loop now that its reply
            // is out; an agreed window close runs GPUI's close path only after the reply too.
            let quit_asked = platform.end_request();
            if window_closed {
                pilot.finish_window_close(cx);
            }
            if closing || window_closed || quit_asked || written.is_err() {
                break;
            }
        }
        cx.update(|cx| cx.quit());
    })
    .detach();
}

/// The GPUI appearance a launch asks for; dark unless light was asked.
fn window_appearance(appearance: Appearance) -> WindowAppearance {
    match appearance {
        Appearance::Light => WindowAppearance::Light,
        _ => WindowAppearance::Dark,
    }
}

#[cfg(test)]
mod tests {
    use super::single_threaded;

    #[test]
    fn the_bus_override_refuses_a_process_with_other_threads() {
        let (started, wait) = std::sync::mpsc::channel();
        let (release, parked) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            started.send(()).unwrap();
            parked.recv().ok();
        });
        wait.recv().unwrap();
        let checked = single_threaded();
        release.send(()).unwrap();
        other.join().unwrap();
        assert!(
            checked
                .unwrap_err()
                .contains("call run first thing in main")
        );
    }

    #[test]
    fn the_launch_appearance_is_what_the_windows_report() {
        use super::window_appearance;
        use gpui_kit::WindowAppearance;
        use gpui_pilot_protocol::Appearance;
        assert_eq!(
            window_appearance(Appearance::Light),
            WindowAppearance::Light
        );
        assert_eq!(window_appearance(Appearance::Dark), WindowAppearance::Dark);
        assert_eq!(
            window_appearance(Appearance::default()),
            WindowAppearance::Dark
        );
    }
}

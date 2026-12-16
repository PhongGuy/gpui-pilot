//! Launch preparation: the private launch directory, the host's environment and the build.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gpui_pilot_protocol::{
    APPEARANCE_VERSION, Appearance, ErrorCode, LaunchParams, MIN_HOST_VERSION, Outcome,
    PROTOCOL_VERSION, PilotError, Reply, Request, WindowInfo,
};
use gpui_pilot_session::sandbox::{self, Bind, Network, Output, Sandbox};
use rustix::fs::OFlags;
use rustix::process::{Pid, Signal, getuid, kill_process_group};

use crate::backend::{Backend, BackendError};
use crate::config::{Checked, ModeConfig};
use crate::error::ToolError;

/// Lines of build or host output a failure reports.
pub(crate) const TAIL_LINES: usize = 40;
/// The most of `host.log`'s end `log_tail` reads, so a flooding app cannot balloon a reply.
const LOG_TAIL_BYTES: u64 = 64 * 1024;
/// Lines of `host.log` quoted in the message when the host exits before connecting.
const EXIT_LOG_LINES: usize = 8;
const EXITED_EARLY: &str = "the host exited before connecting";
/// The longest socket path `sun_path` holds, without its terminating NUL.
pub(crate) const SOCKET_PATH_MAX: usize = 107;
/// The folder in the pilot root holding one locked record per live `gp-` dir.
const LOCKS: &str = "locks";
/// Record names this process holds. The sweep never takes these, even where the filesystem
/// would let this process lock its own record a second time.
static HELD: Mutex<BTreeSet<OsString>> = Mutex::new(BTreeSet::new());

fn held() -> std::sync::MutexGuard<'static, BTreeSet<OsString>> {
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// The launch directory's socket path would not fit in `sun_path`. `Display` names the path,
/// its length and the limit, and suggests a shorter `TMPDIR`.
#[derive(Debug)]
pub(crate) struct SocketPathTooLong {
    pub path: PathBuf,
}

impl std::fmt::Display for SocketPathTooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "socket path {} is {} bytes, over the {SOCKET_PATH_MAX}-byte limit; set a shorter TMPDIR",
            self.path.display(),
            self.path.as_os_str().len(),
        )
    }
}

impl std::error::Error for SocketPathTooLong {}

/// The directory launch directories go under: `tmpdir` (the server's `TMPDIR`) when it is
/// an absolute path, else `/tmp`; a relative or empty value is treated as unset.
pub(crate) fn temp_root(tmpdir: Option<OsString>) -> PathBuf {
    match tmpdir.map(PathBuf::from) {
        Some(path) if path.is_absolute() => path,
        _ => PathBuf::from("/tmp"),
    }
}

/// `temp/gpui-pilot-<uid>`, created 0700 when missing; an error when it is a symlink, not a
/// directory, or owned by another user.
pub(crate) fn pilot_root(temp: &Path) -> std::io::Result<PathBuf> {
    private_dir(temp.join(format!("gpui-pilot-{}", getuid().as_raw())))
}

/// `path`, created 0700 when missing; an error when it is not our own real directory.
fn private_dir(path: PathBuf) -> std::io::Result<PathBuf> {
    let uid = getuid().as_raw();
    match DirBuilder::new().mode(0o700).create(&path) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    // Another user could have planted the name first, so trust only our own real directory.
    let meta = std::fs::symlink_metadata(&path)?;
    if !meta.file_type().is_dir() || meta.uid() != uid {
        return Err(std::io::Error::other(format!(
            "{} is not a directory owned by uid {uid}",
            path.display()
        )));
    }
    Ok(path)
}

/// A `gp-` dir this server owns, proven by an exclusive lock on its record `locks/<name>`.
/// The record lies outside the dir, so the app cannot forge it, and the kernel drops the lock
/// when this process dies. Drop removes the dir, then the record, then releases the lock.
struct Owned {
    path: PathBuf,
    record: PathBuf,
    _lock: File,
}

impl Owned {
    /// A fresh `gp-XXXXXX` (0700) in `root` and its record in `locks`. The record is locked under
    /// a `.new-` name and renamed into place, so no sweep ever sees it unlocked.
    fn create(root: &Path, locks: &Path) -> std::io::Result<Owned> {
        let dir = tempfile::Builder::new()
            .prefix("gp-")
            .rand_bytes(6)
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(root)?;
        let pending = tempfile::Builder::new()
            .prefix(".new-")
            .rand_bytes(6)
            .permissions(Permissions::from_mode(0o600))
            .tempfile_in(locks)?;
        pending.as_file().try_lock().map_err(std::io::Error::from)?;
        let record = locks.join(dir.path().file_name().ok_or(ErrorKind::InvalidInput)?);
        // Named and registered under one guard, so no sweep in this process sees it in between.
        let mut held = held();
        let lock = pending.persist_noclobber(&record).map_err(|e| e.error)?;
        held.insert(dir.path().file_name().unwrap_or_default().to_owned());
        drop(held);
        Ok(Owned {
            path: dir.keep(),
            record,
            _lock: lock,
        })
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // A dir that will not go keeps its record, now unlocked, so a later sweep retries it.
        let removed = match std::fs::remove_dir_all(&self.path) {
            Ok(()) => true,
            Err(error) => error.kind() == ErrorKind::NotFound,
        };
        if removed {
            let _ = std::fs::remove_file(&self.record);
        }
        if let Some(name) = self.path.file_name() {
            held().remove(name);
        }
    }
}

/// Creates `path` afresh as an empty 0600 file, open for reading and writing. The app can plant
/// a link, FIFO or file at the name, so whatever holds it is unlinked first, never opened; a name
/// that reappears before the exclusive create is an error, and a directory is `InTheWay`.
pub(crate) fn private_file(path: &Path) -> std::io::Result<File> {
    sandbox::clear_name(path)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)
}

/// Adds the `in_the_way` detail when `cause` is a directory refused by `private_file`.
pub(crate) fn with_in_the_way(error: ToolError, cause: &std::io::Error) -> ToolError {
    match sandbox::in_the_way(cause) {
        Some(path) => error.with("in_the_way", path),
        None => error,
    }
}

/// Up to `len` bytes of `file` from `offset`, fewer at its end. Positioned reads leave the
/// shared file offset alone, so a child writing through the same description is unaffected.
pub(crate) fn read_span(file: &File, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0; usize::try_from(len).map_err(std::io::Error::other)?];
    let mut got = 0;
    while got < buf.len() {
        match file.read_at(&mut buf[got..], offset + got as u64) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    buf.truncate(got);
    Ok(buf)
}

/// A private `gp-XXXXXX` directory per launch, removed on drop, and a sibling `gp-XXXXXX`
/// holding the session pick dirs. The sibling lies outside the launch dir's writable bind, so
/// the app can never swap the dirs the server writes into.
pub(crate) struct LaunchDir {
    dir: Owned,
    pick: Owned,
    /// The `host.log` this launch created; the name is the app's to replace, the handle is not.
    log: Mutex<Option<File>>,
}

impl LaunchDir {
    /// `pilot_root(temp)`, then `remove_stale` on it, then a fresh `gp-XXXXXX` (0700) in it
    /// holding `home`, `run`, `tmp` (0700) and `data`, plus a sibling `gp-XXXXXX` with the pick
    /// dirs `in` and `out` (0700), each owned through a locked record in `locks` (0700). Before
    /// the `gp-` directory is made, a socket path longer than `SOCKET_PATH_MAX` fails with `ErrorKind::InvalidInput` wrapping `SocketPathTooLong`.
    pub fn create(temp: &Path) -> std::io::Result<LaunchDir> {
        let root = pilot_root(temp)?;
        remove_stale(&root);
        // The random suffix has a fixed width, so a placeholder name measures the real path.
        let socket = root.join("gp-XXXXXX").join("pilot.sock");
        if socket.as_os_str().len() > SOCKET_PATH_MAX {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                SocketPathTooLong { path: socket },
            ));
        }
        let locks = private_dir(root.join(LOCKS))?;
        let launch = LaunchDir {
            dir: Owned::create(&root, &locks)?,
            pick: Owned::create(&root, &locks)?,
            log: Mutex::new(None),
        };
        for sub in [
            launch.home(),
            launch.runtime(),
            launch.tmp(),
            launch.data(),
            launch.pick_in(),
            launch.pick_out(),
        ] {
            DirBuilder::new().mode(0o700).create(sub)?;
        }
        Ok(launch)
    }

    /// Prepares a kept dir for another start: refuses (InvalidInput, naming it) a `home`, `data`,
    /// `run` or `tmp` that is not a real directory, removes the old socket, and empties `run` and
    /// `tmp` (recreated 0700). `home`, `data` and the pick dirs keep their content.
    pub fn reuse(&self) -> std::io::Result<()> {
        // The previous app could have swapped a subdir for a link, so check all before removing.
        for sub in [self.home(), self.data(), self.runtime(), self.tmp()] {
            let real = std::fs::symlink_metadata(&sub).is_ok_and(|m| m.file_type().is_dir());
            if !real {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("{} is not a real directory", sub.display()),
                ));
            }
        }
        match std::fs::remove_file(self.socket()) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        for sub in [self.runtime(), self.tmp()] {
            std::fs::remove_dir_all(&sub)?;
            DirBuilder::new().mode(0o700).create(&sub)?;
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.dir.path
    }

    pub fn socket(&self) -> PathBuf {
        self.path().join("pilot.sock")
    }

    pub fn home(&self) -> PathBuf {
        self.path().join("home")
    }

    pub fn runtime(&self) -> PathBuf {
        self.path().join("run")
    }

    pub fn tmp(&self) -> PathBuf {
        self.path().join("tmp")
    }

    pub fn data(&self) -> PathBuf {
        self.path().join("data")
    }

    pub fn log(&self) -> PathBuf {
        self.path().join("host.log")
    }

    /// Drops the kept `host.log` handle, so `log_tail` is empty until `create_log` runs again.
    pub fn forget_log(&self) {
        *self.log.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Creates `host.log` afresh (`private_file`) and keeps a handle for `log_tail`.
    pub fn create_log(&self) -> std::io::Result<File> {
        let file = private_file(&self.log())?;
        let kept = file.try_clone()?;
        *self.log.lock().unwrap_or_else(|e| e.into_inner()) = Some(kept);
        Ok(file)
    }

    /// Staged pick inputs, bound read-only at the same path inside the sandbox.
    pub fn pick_in(&self) -> PathBuf {
        self.pick.path.join("in")
    }

    /// Redirected save targets, bound writable at the same path inside the sandbox.
    pub fn pick_out(&self) -> PathBuf {
        self.pick.path.join("out")
    }
}

/// Runs `remove` holding the record at `path`, and unlinks the record once it succeeds. Only an
/// unlocked regular file still named by `path`, under a name this process does not hold,
/// counts; any doubt keeps everything. Returns whether `remove` ran and succeeded.
fn with_released(path: &Path, remove: impl FnOnce() -> bool) -> bool {
    let held = held();
    if path.file_name().is_none_or(|name| held.contains(name)) {
        return false;
    }
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)
    else {
        return false;
    };
    let Ok(held) = file.metadata() else {
        return false;
    };
    if !held.file_type().is_file() || file.try_lock().is_err() {
        return false;
    }
    // A sweep that won the lock after another unlinked the record holds a dead inode.
    let current = std::fs::symlink_metadata(path)
        .is_ok_and(|now| now.dev() == held.dev() && now.ino() == held.ino());
    if !current || !remove() {
        return false;
    }
    let _ = std::fs::remove_file(path);
    true
}

/// Removes direct `gp-*` children of `root` that are real directories owned by this user and
/// whose record `root/locks/<name>` no process holds locked, then unlocked records left
/// without a dir. A dir without a record stays. Returns how many dirs it removed.
pub(crate) fn remove_stale(root: &Path) -> usize {
    let uid = getuid().as_raw();
    let ours = |path: &Path| {
        std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir() && m.uid() == uid)
    };
    let locks = root.join(LOCKS);
    let named = |entry: &std::fs::DirEntry| entry.file_name().to_string_lossy().starts_with("gp-");
    let (Ok(entries), true) = (std::fs::read_dir(root), ours(&locks)) else {
        return 0;
    };
    let removed = entries
        .flatten()
        .filter(named)
        .filter(|entry| {
            let path = entry.path();
            ours(&path)
                && with_released(&locks.join(entry.file_name()), || {
                    std::fs::remove_dir_all(&path).is_ok()
                })
        })
        .count();
    for record in std::fs::read_dir(&locks).into_iter().flatten().flatten() {
        let gone = std::fs::symlink_metadata(root.join(record.file_name()))
            .is_err_and(|e| e.kind() == ErrorKind::NotFound);
        if named(&record) && gone {
            with_released(&record.path(), || true);
        }
    }
    removed
}

/// The host's whole environment (decision 4), from the server's `inherited` variables.
pub(crate) fn host_env(
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
    dir: &LaunchDir,
) -> Vec<(OsString, OsString)> {
    let inherited: Vec<_> = inherited.into_iter().collect();
    let pick = |key: &str| {
        inherited
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    let mut env = vec![(
        "PATH".into(),
        pick("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
    )];
    for key in ["LANG", "RUST_LOG", "RUST_BACKTRACE"] {
        if let Some(value) = pick(key) {
            env.push((key.into(), value));
        }
    }
    let home = dir.home();
    let private = [
        ("HOME", home.clone()),
        ("XDG_CONFIG_HOME", home.join(".config")),
        ("XDG_DATA_HOME", home.join(".local/share")),
        ("XDG_CACHE_HOME", home.join(".cache")),
        ("XDG_STATE_HOME", home.join(".local/state")),
        ("XDG_RUNTIME_DIR", dir.runtime()),
        ("TMPDIR", dir.tmp()),
        ("GPUI_PILOT_SOCKET", dir.socket()),
    ];
    env.extend(private.map(|(key, path)| (key.into(), path.into_os_string())));
    env
}

/// The caller's extra app variables in key order. A reserved name, an empty name, a name
/// holding `=` or NUL, or a value holding NUL is `InvalidArgument`.
pub(crate) fn app_env(env: &BTreeMap<String, String>) -> Result<Vec<(String, String)>, ToolError> {
    let invalid = |key: &str, why: &str| {
        ToolError::new(ErrorCode::InvalidArgument, format!("env {key:?}: {why}"))
    };
    env.iter()
        .map(|(key, value)| {
            if key.is_empty() || key.contains(['=', '\0']) {
                return Err(invalid(key, "not a valid variable name"));
            }
            // The sandbox's isolation names, plus the handshake socket the host owns.
            if key == "GPUI_PILOT_SOCKET" || sandbox::is_reserved(key) {
                return Err(invalid(key, "reserved by the pilot's isolation"));
            }
            if value.contains('\0') {
                return Err(invalid(key, "the value holds a NUL byte"));
            }
            Ok((key.clone(), value.clone()))
        })
        .collect()
}

/// The last `n` lines of `text`, joined by newlines.
pub(crate) fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// The last `TAIL_LINES` lines of the last `LOG_TAIL_BYTES` of the `host.log` this launch
/// created, lossily decoded and read through its handle; empty when there is none.
pub(crate) fn log_tail(dir: &LaunchDir) -> String {
    let log = dir.log.lock().unwrap_or_else(|e| e.into_inner());
    let Some(file) = log.as_ref() else {
        return String::new();
    };
    file.metadata()
        .and_then(|meta| {
            let start = meta.len().saturating_sub(LOG_TAIL_BYTES);
            read_span(file, start, meta.len() - start)
        })
        .map(|bytes| tail(&String::from_utf8_lossy(&bytes), TAIL_LINES))
        .unwrap_or_default()
}

/// Whether the server's own executable path (from `current_exe`) was replaced or removed
/// since it started: Linux appends " (deleted)" to `/proc/self/exe`, or the path is gone.
/// The session sandbox binds this path, so a stale one would fail inside bwrap.
pub(crate) fn exe_was_replaced(exe: &Path) -> bool {
    exe.as_os_str().as_encoded_bytes().ends_with(b" (deleted)") || !exe.exists()
}

/// Runs `argv` in `root`; empty is no build. A spawn error or a non-zero exit is
/// `BuildFailed` with detail `log_tail`. Returns the elapsed time.
pub(crate) fn run_build(argv: &[String], root: &Path) -> Result<Duration, ToolError> {
    let Some((program, args)) = argv.split_first() else {
        return Ok(Duration::ZERO);
    };
    let failed = |message: String, output: &str| {
        ToolError::new(ErrorCode::BuildFailed, message).with("log_tail", tail(output, TAIL_LINES))
    };
    let start = Instant::now();
    // One pipe for both streams keeps their interleaving in the tail.
    let (mut reader, writer) =
        std::io::pipe().map_err(|e| failed(format!("could not open a pipe: {e}"), ""))?;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(
            writer
                .try_clone()
                .map_err(|e| failed(format!("could not open a pipe: {e}"), ""))?,
        )
        .stderr(writer);
    let child = command.spawn();
    // The Command holds the pipe's write ends; drop it so the read sees end of stream.
    drop(command);
    let mut child = child.map_err(|e| failed(format!("could not start `{program}`: {e}"), ""))?;
    let mut output = Vec::new();
    let read = reader.read_to_end(&mut output);
    let status = child.wait();
    let output = String::from_utf8_lossy(&output);
    match (read, status) {
        (Ok(_), Ok(status)) if status.success() => Ok(start.elapsed()),
        (_, Ok(status)) => Err(failed(
            format!("build `{}` exited with {status}", argv.join(" ")),
            &output,
        )),
        (_, Err(e)) => Err(failed(
            format!("could not wait for the build: {e}"),
            &output,
        )),
    }
}

/// How long a launch waits at each stage of the handshake.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Timeouts {
    /// From spawn until the host connects to the socket.
    pub socket: Duration,
    /// From connect until the `Hello` reply, which follows the app's `open`.
    pub hello: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            socket: Duration::from_secs(10),
            hello: Duration::from_secs(30),
        }
    }
}

/// A child leading its own process group; dropping it kills the whole group and reaps the
/// child, so neither the host nor anything it started outlives the server's hold on it.
pub(crate) struct ProcessGroup(Child);

impl ProcessGroup {
    /// Takes a child spawned with `process_group(0)`.
    pub fn new(child: Child) -> ProcessGroup {
        ProcessGroup(child)
    }

    pub fn child(&mut self) -> &mut Child {
        &mut self.0
    }

    /// The group leader's pid (the host, or the sandbox's outermost process).
    pub fn id(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let _ = kill_process_group(Pid::from_child(&self.0), Signal::KILL);
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A connected host that has answered `Hello`.
pub(crate) struct Host {
    pub group: ProcessGroup,
    pub backend: Backend,
    pub pid: u32,
    /// Whether the app settled before the host answered `Hello`.
    pub settled: bool,
    /// The rate the app's display really runs at, in millihertz, from `Hello`.
    pub refresh_mhz: u32,
    /// The protocol the `Hello` negotiated: `PROTOCOL_VERSION`, or an older host's.
    pub version: u32,
}

/// The headless host: `section.binary` with `section.args` then `params.args`, env_clear plus
/// `host_env` then `env`, in the launch directory.
pub(crate) fn host_command(
    section: &ModeConfig,
    root: &Path,
    dir: &LaunchDir,
    params: &LaunchParams,
    env: &[(String, String)],
) -> Command {
    let mut command = Command::new(root.join(&section.binary));
    command
        .args(&section.args)
        .args(&params.args)
        .env_clear()
        .envs(host_env(std::env::vars_os(), dir))
        .envs(env.iter().map(|(key, value)| (key, value)))
        .current_dir(dir.path());
    command
}

/// `exe session-agent [--env K=V].. [--pin DEV:INO:/PATH].. -- <root/binary> <section.args>..`
/// wrapped by a `Sandbox` on `dir` with `output`, `network` and pasta's `host_ports`. Binds:
/// `exe` and the binary read-only, then each of `binds` (its pin passed as `--pin`), then
/// `dir.pick_in()` read-only and `dir.pick_out()` writable. Vars:
/// `GPUI_PILOT_SOCKET=dir.socket()`. `Sandbox::prepare` runs here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn session_command(
    section: &ModeConfig,
    binds: &[Checked],
    root: &Path,
    dir: &LaunchDir,
    exe: &Path,
    output: Output,
    network: Network,
    host_ports: &[u16],
    env: &[(String, String)],
) -> std::io::Result<Command> {
    let binary = root.join(&section.binary);
    let mut sandbox = Sandbox::new(dir.path(), output);
    sandbox.network = network;
    sandbox.host_ports = host_ports.to_vec();
    // The pick dirs are bound last, at their host paths, so a path the server returns names
    // the same file inside; files the server adds later still show inside.
    sandbox.binds = [Bind::ro(exe), Bind::ro(&binary)]
        .into_iter()
        .chain(binds.iter().map(|checked| checked.bind.clone()))
        .chain([Bind::ro(dir.pick_in()), Bind::rw(dir.pick_out())])
        .collect();
    sandbox.vars = vec![(
        "GPUI_PILOT_SOCKET".to_owned(),
        dir.socket().display().to_string(),
    )];
    sandbox.prepare()?;
    // The agent takes the app's variables as flags, since the sandbox clears the environment.
    let mut args: Vec<OsString> = vec!["session-agent".into()];
    for (key, value) in env {
        args.push("--env".into());
        args.push(format!("{key}={value}").into());
    }
    for checked in binds {
        args.push("--pin".into());
        args.push(checked.pin.to_arg());
    }
    args.push("--".into());
    args.push(binary.into_os_string());
    args.extend(section.args.iter().map(OsString::from));
    let mut command = sandbox.command(exe, &args);
    command.current_dir(dir.path());
    Ok(command)
}

/// Spawns `section.binary` through `host_command` and hands it to `start_host`. A host built
/// for an older protocol refuses our `Hello`, names its own version and exits, so a
/// `ProtocolMismatch` is retried once with a fresh host at that version when the server still
/// serves it; a newer or too-old host's refusal is rewritten to name the fix
/// (`classify_mismatch`), and any other refusal is returned as it came.
pub(crate) fn spawn_host(
    section: &ModeConfig,
    root: &Path,
    dir: &LaunchDir,
    params: LaunchParams,
    env: &[(String, String)],
    timeouts: Timeouts,
) -> Result<(Host, WindowInfo), ToolError> {
    let command = host_command(section, root, dir, &params, env);
    match start_host(command, dir, params.clone(), PROTOCOL_VERSION, timeouts) {
        Err(error) if error.error.code == ErrorCode::ProtocolMismatch => {
            let version = match classify_mismatch(error) {
                Mismatch::Retry(version) => version,
                Mismatch::Refuse(error) => return Err(*error),
            };
            refuse_retry(&params, version)?;
            // The refused host left its socket file behind; the retry binds the path again.
            let _ = std::fs::remove_file(dir.socket());
            let command = host_command(section, root, dir, &params, env);
            start_host(command, dir, params, version, timeouts)
        }
        started => started,
    }
}

/// Refuses to retry a launch at `version` when the host would silently drop a field it uses.
fn refuse_retry(params: &LaunchParams, version: u32) -> Result<(), ToolError> {
    // A pre-13 host ignores the unknown field and would report dark while the agent asked for light.
    if params.appearance == Appearance::Light && version < APPEARANCE_VERSION {
        return Err(ToolError::new(
            ErrorCode::Unsupported,
            format!(
                "`appearance: light` needs a host built from v0.10.0 or later; \
                 this host speaks protocol {version}"
            ),
        ));
    }
    Ok(())
}

/// The protocol a host named in its `ProtocolMismatch` refusal ("..., this host speaks N",
/// worded so by every host since protocol 7).
fn named_version(refusal: &str) -> Option<u32> {
    let (_, named) = refusal.rsplit_once("this host speaks ")?;
    named.trim().parse().ok()
}

/// What `spawn_host` does with a host's `ProtocolMismatch`.
enum Mismatch {
    /// Start a fresh host at this older, still served version.
    Retry(u32),
    /// Return this error: rewritten for a newer or too-old host, unchanged otherwise.
    Refuse(Box<ToolError>),
}

/// Sorts a refusal by the version it names: a served older one is retried, one outside the
/// served range gets a message naming which side to move, and anything else passes through.
fn classify_mismatch(mut error: ToolError) -> Mismatch {
    let Some(host) = named_version(&error.error.message) else {
        return Mismatch::Refuse(Box::new(error));
    };
    let fix = if host > PROTOCOL_VERSION {
        format!(
            "the app's host speaks protocol {host}, newer than this MCP server's {PROTOCOL_VERSION}: \
             the server process is older than the installed gpui-pilot or the app's host tag. \
             Restart (reconnect) the MCP server, or install the gpui-pilot tag the app's host pins."
        )
    } else if host < MIN_HOST_VERSION {
        format!(
            "the app's host speaks protocol {host}, older than the oldest this server serves \
             ({MIN_HOST_VERSION}): move the app's gpui-pilot-host to a newer tag and rebuild its \
             pilot binary."
        )
    } else if host < PROTOCOL_VERSION {
        return Mismatch::Retry(host);
    } else {
        return Mismatch::Refuse(Box::new(error));
    };
    let original = std::mem::replace(&mut error.error.message, fix);
    Mismatch::Refuse(Box::new(
        error
            .with("host_version", host)
            .with("server_version", PROTOCOL_VERSION)
            .with("min_host_version", MIN_HOST_VERSION)
            .with("host_message", original),
    ))
}

/// Spawns `command` with output to `host.log` (a `private_file`), `process_group(0)` and
/// stdin null; waits for it to connect and sends `Hello { version, launch:
/// params }`. Failures before the reply are `LaunchFailed` with `log_tail`; an error reply
/// (such as `ProtocolMismatch`) passes through with `log_tail` added. The child is killed
/// with its group on every failure.
pub(crate) fn start_host(
    mut command: Command,
    dir: &LaunchDir,
    params: LaunchParams,
    version: u32,
    timeouts: Timeouts,
) -> Result<(Host, WindowInfo), ToolError> {
    // A failure before this launch's log exists must not quote the previous launch's log.
    dir.forget_log();
    let failed = |message: String| {
        ToolError::new(ErrorCode::LaunchFailed, message).with("log_tail", log_tail(dir))
    };
    // Listening before the spawn means the host can never connect ahead of the socket.
    let listener = UnixListener::bind(dir.socket())
        .and_then(|listener| listener.set_nonblocking(true).map(|()| listener))
        .map_err(|e| failed(format!("cannot listen on {}: {e}", dir.socket().display())))?;
    let log = dir.create_log().map_err(|e| {
        with_in_the_way(
            failed(format!("cannot create {}: {e}", dir.log().display())),
            &e,
        )
    })?;
    let log_err = log
        .try_clone()
        .map_err(|e| failed(format!("cannot share {}: {e}", dir.log().display())))?;
    let child = command
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log_err)
        .process_group(0)
        .spawn()
        .map_err(|e| {
            let program = Path::new(command.get_program()).display().to_string();
            failed(format!("cannot start {program}: {e}"))
        })?;
    // From here every early return drops the group, which kills and reaps the host.
    let mut group = ProcessGroup::new(child);
    match connect(&listener, group.child(), params, version, timeouts) {
        Ok((
            backend,
            Hello {
                pid,
                window,
                settled,
                refresh_mhz,
            },
        )) => Ok((
            Host {
                group,
                backend,
                pid,
                settled,
                refresh_mhz,
                version,
            },
            window,
        )),
        Err(Connect::Failed(message)) => {
            // The sandbox's own error (such as a missing bind source) lands only in host.log, so
            // an early exit carries its last lines in the message, not just in `log_tail`.
            let log = tail(&log_tail(dir), EXIT_LOG_LINES);
            if message.starts_with(EXITED_EARLY) && !log.is_empty() {
                Err(failed(format!("{message}\n{log}")))
            } else {
                Err(failed(message))
            }
        }
        Err(Connect::Refused(error)) => {
            Err(ToolError::from(*error).with("log_tail", log_tail(dir)))
        }
    }
}

/// Why a handshake ended without a host: a launch failure's message, or the host's own error.
enum Connect {
    Failed(String),
    Refused(Box<PilotError>),
}

/// What the host's `Hello` reply reports.
struct Hello {
    pid: u32,
    window: WindowInfo,
    settled: bool,
    refresh_mhz: u32,
}

/// Accepts the host's connection and exchanges `Hello`, watching for an early exit.
fn connect(
    listener: &UnixListener,
    child: &mut Child,
    params: LaunchParams,
    version: u32,
    timeouts: Timeouts,
) -> Result<(Backend, Hello), Connect> {
    // Poll the non-blocking accept so a host that dies early fails now, not at the timeout.
    let deadline = Instant::now() + timeouts.socket;
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => return Err(Connect::Failed(format!("stage socket: {e}"))),
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(Connect::Failed(format!("{EXITED_EARLY}: {status}")));
        }
        if Instant::now() >= deadline {
            return Err(Connect::Failed(format!(
                "stage socket: no connection within {:?}",
                timeouts.socket
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let hello = |why: String| Connect::Failed(format!("stage hello: {why}"));
    let mut backend = stream
        .set_nonblocking(false)
        .and_then(|()| Backend::new(stream))
        .map_err(|e| hello(e.to_string()))?;
    let request = Request::Hello {
        version,
        launch: params,
    };
    match backend.call(request, timeouts.hello) {
        Ok(Outcome::Ok(Reply::Hello {
            pid,
            window,
            settled,
            refresh_mhz,
            ..
        })) => Ok((
            backend,
            Hello {
                pid,
                window,
                settled,
                refresh_mhz,
            },
        )),
        Ok(Outcome::Err(error)) => Err(Connect::Refused(Box::new(error))),
        Ok(other) => Err(hello(format!("unexpected reply {other:?}"))),
        Err(BackendError::Closed) => match child.try_wait() {
            Ok(Some(status)) => Err(hello(format!("the host exited: {status}"))),
            _ => Err(hello("the host closed the socket".into())),
        },
        Err(BackendError::Timeout) => Err(hello(format!("no reply within {:?}", timeouts.hello))),
        Err(BackendError::Malformed(why)) => Err(hello(format!("malformed reply: {why}"))),
        Err(BackendError::Stalled(why)) => Err(hello(why.into())),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    fn refused(host: u32) -> ToolError {
        ToolError::new(
            ErrorCode::ProtocolMismatch,
            format!("the server speaks version {PROTOCOL_VERSION}, this host speaks {host}"),
        )
        .with("log_tail", "host log")
    }

    #[test]
    fn a_light_launch_is_not_retried_on_a_host_before_protocol_thirteen() {
        let mut params = LaunchParams::new(640.0, 400.0, 1.0, "/d".into(), Vec::new());
        for old in [MIN_HOST_VERSION, 12] {
            assert!(
                refuse_retry(&params, old).is_ok(),
                "a dark launch retries at {old}"
            );
        }
        params.appearance = Appearance::Light;
        for old in [MIN_HOST_VERSION, 12] {
            let error = refuse_retry(&params, old).unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unsupported);
            let message = &error.error.message;
            assert!(
                message.contains("appearance")
                    && message.contains("v0.10.0")
                    && message.contains(&format!("protocol {old}")),
                "{message}"
            );
        }
        assert!(refuse_retry(&params, APPEARANCE_VERSION).is_ok());
    }

    #[test]
    fn a_refusal_names_the_host_version_or_nothing() {
        assert_eq!(
            named_version("the server speaks version 12, this host speaks 8"),
            Some(8)
        );
        assert_eq!(
            named_version("the server speaks version 12, this host speaks 13\n"),
            Some(13)
        );
        assert_eq!(named_version("version mismatch"), None);
        assert_eq!(named_version("server speaks 1, host speaks 2"), None);
    }

    #[test]
    fn a_refusal_naming_a_served_older_version_is_retried_at_it() {
        for version in [MIN_HOST_VERSION, 8, PROTOCOL_VERSION - 1] {
            let Mismatch::Retry(at) = classify_mismatch(refused(version)) else {
                panic!("{version} was not retried");
            };
            assert_eq!(at, version);
        }
    }

    #[test]
    fn a_newer_host_is_refused_naming_a_server_restart() {
        let newer = PROTOCOL_VERSION + 1;
        let Mismatch::Refuse(error) = classify_mismatch(refused(newer)) else {
            panic!("a newer host was retried");
        };
        assert_eq!(error.code(), ErrorCode::ProtocolMismatch);
        let message = &error.error.message;
        assert!(
            message.starts_with(&format!(
                "the app's host speaks protocol {newer}, newer than this MCP server's {PROTOCOL_VERSION}"
            )),
            "{message}"
        );
        assert!(
            message.contains("Restart (reconnect) the MCP server"),
            "{message}"
        );
        assert_eq!(error.details["host_version"], serde_json::json!(newer));
        assert_eq!(
            error.details["server_version"],
            serde_json::json!(PROTOCOL_VERSION)
        );
        assert_eq!(
            error.details["min_host_version"],
            serde_json::json!(MIN_HOST_VERSION)
        );
        assert_eq!(
            error.details["host_message"],
            serde_json::json!(refused(newer).error.message)
        );
        assert_eq!(error.details["log_tail"], serde_json::json!("host log"));
    }

    #[test]
    fn a_too_old_host_is_refused_naming_a_newer_host_tag() {
        let older = MIN_HOST_VERSION - 1;
        let Mismatch::Refuse(error) = classify_mismatch(refused(older)) else {
            panic!("a too-old host was retried");
        };
        assert_eq!(error.code(), ErrorCode::ProtocolMismatch);
        let message = &error.error.message;
        assert!(
            message.starts_with(&format!(
                "the app's host speaks protocol {older}, older than the oldest this server serves ({MIN_HOST_VERSION})"
            )),
            "{message}"
        );
        assert!(message.ends_with("rebuild its pilot binary."), "{message}");
        assert_eq!(error.details["host_version"], serde_json::json!(older));
        assert_eq!(error.details["log_tail"], serde_json::json!("host log"));
    }

    #[test]
    fn an_unreadable_or_same_version_refusal_passes_through_unchanged() {
        for text in [
            "version mismatch".to_owned(),
            format!(
                "the server speaks version {PROTOCOL_VERSION}, this host speaks {PROTOCOL_VERSION}"
            ),
        ] {
            let error = ToolError::new(ErrorCode::ProtocolMismatch, text.clone());
            let Mismatch::Refuse(error) = classify_mismatch(error) else {
                panic!("{text} was retried");
            };
            assert_eq!(error.error.message, text);
            assert!(error.details.is_empty(), "{:?}", error.details);
        }
    }

    fn os(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    }

    // Launch directories go under /tmp so a long caller TMPDIR cannot overflow the socket path.
    pub(crate) fn short_temp() -> tempfile::TempDir {
        tempfile::Builder::new().tempdir_in("/tmp").unwrap()
    }

    #[test]
    fn a_reused_launch_dir_keeps_home_and_data_and_empties_run_and_tmp() {
        let parent = short_temp();
        let dir = LaunchDir::create(parent.path()).unwrap();
        std::fs::write(dir.home().join("settings"), "kept").unwrap();
        std::fs::write(dir.data().join("clicks"), "2").unwrap();
        std::fs::write(dir.runtime().join("wayland-0.lock"), "").unwrap();
        std::fs::create_dir(dir.tmp().join("scratch")).unwrap();
        std::fs::write(dir.socket(), "").unwrap();
        dir.reuse().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.home().join("settings")).unwrap(),
            "kept"
        );
        assert_eq!(
            std::fs::read_to_string(dir.data().join("clicks")).unwrap(),
            "2"
        );
        assert_eq!(std::fs::read_dir(dir.runtime()).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(dir.tmp()).unwrap().count(), 0);
        assert!(!dir.socket().exists());
        for sub in [dir.runtime(), dir.tmp()] {
            let mode = std::fs::metadata(&sub).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", sub.display());
        }
    }

    #[test]
    fn a_reused_launch_dir_refuses_a_symlinked_subdir() {
        let parent = short_temp();
        let dir = LaunchDir::create(parent.path()).unwrap();
        let elsewhere = short_temp();
        std::fs::write(elsewhere.path().join("victim"), "x").unwrap();
        std::fs::remove_dir(dir.runtime()).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), dir.runtime()).unwrap();
        let error = dir.reuse().unwrap_err();
        assert!(error.to_string().contains("run"), "{error}");
        assert!(
            elsewhere.path().join("victim").exists(),
            "nothing behind the link was removed"
        );
    }

    #[test]
    fn the_host_environment_keeps_only_the_allow_list() {
        let parent = short_temp();
        let dir = LaunchDir::create(parent.path()).unwrap();
        let inherited = os(&[
            ("PATH", "/opt/bin:/usr/bin"),
            ("LANG", "C.UTF-8"),
            ("DISPLAY", ":0"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
            ("HOME", "/home/someone"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("SSH_AUTH_SOCK", "/run/user/1000/ssh"),
        ]);
        let env = host_env(inherited, &dir);
        let get = |key: &str| {
            env.iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| PathBuf::from(v))
        };
        let mut keys: Vec<_> = env
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "GPUI_PILOT_SOCKET",
                "HOME",
                "LANG",
                "PATH",
                "TMPDIR",
                "XDG_CACHE_HOME",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_RUNTIME_DIR",
                "XDG_STATE_HOME",
            ]
        );
        assert_eq!(get("PATH"), Some("/opt/bin:/usr/bin".into()));
        assert_eq!(get("HOME"), Some(dir.home()));
        assert_eq!(get("XDG_RUNTIME_DIR"), Some(dir.runtime()));
        assert_eq!(get("TMPDIR"), Some(dir.tmp()));
        assert_eq!(get("GPUI_PILOT_SOCKET"), Some(dir.socket()));
        assert!(get("XDG_CONFIG_HOME").unwrap().starts_with(dir.path()));
        let bare = host_env(Vec::new(), &dir);
        assert!(
            bare.iter()
                .any(|(k, v)| k == "PATH" && v == "/usr/bin:/bin")
        );
    }

    #[test]
    fn a_launch_dir_is_private_owned_and_removed_on_drop() {
        let temp = short_temp();
        let dir = LaunchDir::create(temp.path()).unwrap();
        let path = dir.path().to_path_buf();
        let root = temp
            .path()
            .join(format!("gpui-pilot-{}", getuid().as_raw()));
        assert_eq!(path.parent(), Some(root.as_path()));
        assert!(
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("gp-")
        );
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for private in [root.clone(), path.clone(), dir.runtime(), dir.tmp()] {
            assert_eq!(mode(&private), 0o700, "{}", private.display());
        }
        assert_eq!(mode(&root.join("locks")), 0o700);
        let pick = dir.pick_in().parent().unwrap().to_path_buf();
        let records = [&path, &pick].map(|d| root.join("locks").join(d.file_name().unwrap()));
        for record in &records {
            assert_eq!(mode(record), 0o600, "{}", record.display());
            assert!(matches!(
                File::open(record).unwrap().try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
        }
        assert!(!path.join("owner").exists() && !pick.join("owner").exists());
        assert!(dir.socket().as_os_str().len() <= SOCKET_PATH_MAX);
        drop(dir);
        for gone in [&path, &pick, &records[0], &records[1]] {
            assert!(gone.symlink_metadata().is_err(), "{}", gone.display());
        }
    }

    #[test]
    fn a_relative_or_missing_tmpdir_means_tmp() {
        assert_eq!(temp_root(None), PathBuf::from("/tmp"));
        assert_eq!(temp_root(Some("".into())), PathBuf::from("/tmp"));
        assert_eq!(
            temp_root(Some("relative/tmp".into())),
            PathBuf::from("/tmp")
        );
        assert_eq!(
            temp_root(Some("/var/tmp".into())),
            PathBuf::from("/var/tmp")
        );
    }

    #[test]
    fn a_socket_path_over_the_limit_is_refused_by_name() {
        let parent = short_temp();
        let long = parent.path().join("t".repeat(90));
        std::fs::create_dir(&long).unwrap();
        let Err(error) = LaunchDir::create(&long) else {
            panic!("a launch dir under {} was created", long.display());
        };
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        let named = error
            .get_ref()
            .and_then(|e| e.downcast_ref::<SocketPathTooLong>());
        assert!(named.is_some(), "{error}");
        let length = named.unwrap().path.as_os_str().len();
        assert!(length > SOCKET_PATH_MAX, "{error}");
        assert!(error.to_string().contains("107"), "{error}");
        assert!(error.to_string().contains(&length.to_string()), "{error}");
        let root = long.join(format!("gpui-pilot-{}", getuid().as_raw()));
        let left = std::fs::read_dir(&root).map(|d| d.count()).unwrap_or(0);
        assert_eq!(left, 0, "no launch directory is left behind");
    }

    #[test]
    fn a_symlinked_pilot_root_is_refused_and_private_files_are_0600() {
        let temp = short_temp();
        let elsewhere = tempfile::tempdir().unwrap();
        let root = temp
            .path()
            .join(format!("gpui-pilot-{}", getuid().as_raw()));
        std::os::unix::fs::symlink(elsewhere.path(), &root).unwrap();
        assert!(LaunchDir::create(temp.path()).is_err());
        let file = elsewhere.path().join("log");
        private_file(&file).unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::write(&file, "ours").unwrap();
        let link = elsewhere.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        private_file(&link).unwrap();
        let replaced = std::fs::symlink_metadata(&link).unwrap();
        assert!(replaced.file_type().is_file(), "the link was replaced");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "ours",
            "never followed"
        );
    }

    #[test]
    fn a_planted_directory_is_refused_by_name_and_left_alone() {
        let temp = short_temp();
        let planted = temp.path().join("host.log");
        std::fs::create_dir(&planted).unwrap();
        std::fs::write(planted.join("theirs"), "kept").unwrap();
        let error = private_file(&planted).unwrap_err();
        assert_eq!(
            sandbox::in_the_way(&error),
            Some(planted.as_path()),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(planted.join("theirs")).unwrap(),
            "kept"
        );
    }

    #[test]
    fn a_planted_fifo_is_replaced_without_blocking() {
        let temp = short_temp();
        let fifo = temp.path().join("shot-1.png");
        let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        let (done, opened) = std::sync::mpsc::channel();
        let path = fifo.clone();
        std::thread::spawn(move || done.send(private_file(&path).map(|_| ())));
        let result = opened.recv_timeout(Duration::from_secs(2));
        assert!(
            matches!(result, Ok(Ok(()))),
            "blocked or failed: {result:?}"
        );
        assert!(
            std::fs::symlink_metadata(&fifo)
                .unwrap()
                .file_type()
                .is_file()
        );
    }

    #[test]
    fn the_log_tail_never_follows_a_link_swapped_in_for_host_log() {
        let parent = short_temp();
        let dir = LaunchDir::create(parent.path()).unwrap();
        let marker = parent.path().join("marker");
        std::fs::write(&marker, "FOREIGN-MARKER").unwrap();
        let script = format!(
            "echo ours; rm {log}; ln -s {marker} {log}; exit 1",
            log = dir.log().display(),
            marker = marker.display(),
        );
        let quick = Timeouts {
            socket: Duration::from_secs(2),
            hello: Duration::from_secs(1),
        };
        let section = section("/bin/sh", &["-c", &script]);
        let Err(error) = spawn_host(&section, Path::new("/"), &dir, params(&dir), &[], quick)
        else {
            panic!("launched");
        };
        let tail = error.details["log_tail"].as_str().unwrap();
        assert!(tail.contains("ours"), "{tail}");
        assert!(!tail.contains("FOREIGN"), "{tail}");
        assert!(!error.error.message.contains("FOREIGN"));
    }

    #[test]
    fn a_relaunch_failing_before_its_log_quotes_no_old_tail() {
        let parent = short_temp();
        let dir = LaunchDir::create(parent.path()).unwrap();
        writeln!(dir.create_log().unwrap(), "OLD-LAUNCH").unwrap();
        // A file at the socket path makes the next launch fail at its bind.
        std::fs::write(dir.socket(), "").unwrap();
        let quick = Timeouts {
            socket: Duration::from_secs(1),
            hello: Duration::from_secs(1),
        };
        let command = Command::new("/usr/bin/true");
        let Err(error) = start_host(command, &dir, params(&dir), PROTOCOL_VERSION, quick) else {
            panic!("launched");
        };
        assert!(
            error.error.message.contains("cannot listen"),
            "{}",
            error.error.message
        );
        assert_eq!(error.details["log_tail"], serde_json::json!(""));
    }

    #[test]
    fn a_huge_host_log_gives_a_bounded_tail() {
        let parent = short_temp();
        let dir = LaunchDir::create(parent.path()).unwrap();
        let quick = Timeouts {
            socket: Duration::from_secs(10),
            hello: Duration::from_secs(1),
        };
        let script = "head -c 200000000 /dev/zero | tr '\\0' x; exit 1";
        let section = section("/bin/sh", &["-c", script]);
        let Err(error) = spawn_host(&section, Path::new("/"), &dir, params(&dir), &[], quick)
        else {
            panic!("launched");
        };
        let tail = error.details["log_tail"].as_str().unwrap();
        assert!(tail.starts_with('x'), "the tail holds the log's end");
        assert!(tail.len() <= 64 * 1024, "{} bytes", tail.len());
    }

    /// `root/locks`, made 0700 when missing.
    fn locks(root: &Path) -> PathBuf {
        let locks = root.join("locks");
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&locks)
            .unwrap();
        locks
    }

    /// `root/locks/<name>` as an unlocked record.
    fn record(root: &Path, name: &str) -> PathBuf {
        let path = locks(root).join(name);
        std::fs::write(&path, "").unwrap();
        path
    }

    #[test]
    fn stale_launch_dirs_with_an_unlocked_record_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let path = root.path().join(name);
            std::fs::create_dir(&path).unwrap();
            path
        };
        let stale = make("gp-dead01");
        let stale_record = record(root.path(), "gp-dead01");
        let live = make("gp-live01");
        let held = File::open(record(root.path(), "gp-live01")).unwrap();
        held.try_lock().unwrap();
        let foreign = make("gp-other1");
        let unrelated = make("keep-me");
        record(root.path(), "keep-me");
        // A symlink named like a launch dir, pointing at a victim, with an unlocked record.
        let victim = tempfile::tempdir().unwrap();
        std::fs::write(victim.path().join("precious"), "keep").unwrap();
        std::os::unix::fs::symlink(victim.path(), root.path().join("gp-link01")).unwrap();
        record(root.path(), "gp-link01");
        // A launch dir whose record is a symlink to an unlocked file.
        let linked_record = make("gp-lnkrec");
        let target = victim.path().join("record");
        std::fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, root.path().join("locks/gp-lnkrec")).unwrap();

        assert_eq!(remove_stale(root.path()), 1);
        assert!(!stale.exists() && !stale_record.exists());
        assert!(live.exists() && foreign.exists() && unrelated.exists() && linked_record.exists());
        assert!(root.path().join("gp-link01").symlink_metadata().is_ok());
        assert_eq!(
            std::fs::read_to_string(victim.path().join("precious")).unwrap(),
            "keep"
        );
        drop(held);
    }

    #[test]
    fn a_dead_pid_forged_into_a_live_launch_dir_keeps_it() {
        let temp = short_temp();
        let dir = LaunchDir::create(temp.path()).unwrap();
        let pick = dir.pick_in().parent().unwrap().to_path_buf();
        for forged in [dir.path(), &pick] {
            std::fs::write(forged.join("owner"), u32::MAX.to_string()).unwrap();
        }
        let root = dir.path().parent().unwrap();

        assert_eq!(remove_stale(root), 0);
        assert!(dir.path().exists() && pick.exists());
    }

    #[test]
    fn a_record_locked_by_another_process_keeps_the_dir() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("gp-held01");
        std::fs::create_dir(&dir).unwrap();
        let path = record(root.path(), "gp-held01");
        let _holder = ProcessGroup::new(
            Command::new("flock")
                .arg(&path)
                .args(["sleep", "30"])
                .stdin(Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let locked = (0..250).any(|_| {
            let busy = matches!(
                File::open(&path).unwrap().try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            );
            if !busy {
                std::thread::sleep(Duration::from_millis(20));
            }
            busy
        });
        assert!(locked, "flock never took the record");

        assert_eq!(remove_stale_bounded(root.path()), 0);
        assert!(dir.exists() && path.exists());
    }

    #[test]
    fn a_dir_without_a_record_is_kept() {
        let root = tempfile::tempdir().unwrap();
        // An older server's dir: a dead pid in its inner `owner`, no record.
        let legacy = root.path().join("gp-legacy");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("owner"), u32::MAX.to_string()).unwrap();
        record(root.path(), "gp-other1");
        std::fs::create_dir(root.path().join("gp-other1")).unwrap();

        assert_eq!(remove_stale(root.path()), 1);
        assert!(legacy.exists());
    }

    #[test]
    fn an_unlocked_record_without_its_dir_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let orphan = record(root.path(), "gp-gone01");
        let held_path = record(root.path(), "gp-held01");
        let held = File::open(&held_path).unwrap();
        held.try_lock().unwrap();
        // A record still being made is no record yet.
        let pending = record(root.path(), ".new-abcdef");

        assert_eq!(remove_stale(root.path()), 0);
        assert!(!orphan.exists());
        assert!(held_path.exists() && pending.exists());
        drop(held);
    }

    /// Runs `remove_stale` off the test thread, so a blocked open fails the test instead of hanging it.
    fn remove_stale_bounded(root: &Path) -> usize {
        let (done, wait) = std::sync::mpsc::channel();
        let root = root.to_path_buf();
        std::thread::spawn(move || done.send(remove_stale(&root)));
        wait.recv_timeout(Duration::from_secs(5))
            .expect("remove_stale blocked on a record")
    }

    #[test]
    fn a_symlinked_locks_dir_keeps_every_dir_and_fails_the_launch() {
        let temp = short_temp();
        let root = pilot_root(temp.path()).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("gp-dead01"), "").unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.join(LOCKS)).unwrap();
        let dir = root.join("gp-dead01");
        std::fs::create_dir(&dir).unwrap();

        assert_eq!(remove_stale(&root), 0);
        assert!(dir.exists());
        assert!(LaunchDir::create(temp.path()).is_err());
    }

    #[test]
    fn a_record_this_process_holds_is_kept_even_when_unlocked() {
        let root = tempfile::tempdir().unwrap();
        // Stands in for a filesystem where this process could re-take its own lock.
        let name = "gp-mine01";
        let dir = root.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        let path = record(root.path(), name);
        held().insert(name.into());

        let swept = remove_stale(root.path());
        held().remove(std::ffi::OsStr::new(name));
        assert_eq!(swept, 0);
        assert!(dir.exists() && path.exists());
    }

    #[test]
    fn a_fifo_record_keeps_the_dir_without_blocking() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("gp-fifo01");
        std::fs::create_dir(&dir).unwrap();
        let path = locks(root.path()).join("gp-fifo01");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &path,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();

        assert_eq!(remove_stale_bounded(root.path()), 0);
        assert!(dir.exists());
    }

    #[test]
    fn a_record_that_is_no_regular_file_keeps_the_dir() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("gp-dirrec");
        std::fs::create_dir(&folder).unwrap();
        std::fs::create_dir(locks(root.path()).join("gp-dirrec")).unwrap();

        assert_eq!(remove_stale_bounded(root.path()), 0);
        assert!(folder.exists());
    }

    #[test]
    fn a_build_reports_its_time_or_its_last_lines() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(run_build(&[], root.path()).unwrap(), Duration::ZERO);
        let ok = ["sh", "-c", "echo fine"].map(String::from);
        assert!(run_build(&ok, root.path()).is_ok());
        let failing = ["sh", "-c", "seq 1 50; echo oops >&2; exit 3"].map(String::from);
        let error = run_build(&failing, root.path()).unwrap_err();
        assert_eq!(error.code(), ErrorCode::BuildFailed);
        let tail = error.details["log_tail"].as_str().unwrap().to_owned();
        assert_eq!(tail.lines().count(), TAIL_LINES);
        assert!(
            tail.starts_with("12\n") && tail.ends_with("50\noops"),
            "{tail}"
        );
        let missing = ["/nonexistent/cargo".to_string()];
        assert_eq!(
            run_build(&missing, root.path()).unwrap_err().code(),
            ErrorCode::BuildFailed
        );
    }

    #[test]
    fn a_host_that_connects_but_never_answers_hello_is_launch_failed() {
        let parent = short_temp();
        let dir = LaunchDir::create(parent.path()).unwrap();
        let pid_file = parent.path().join("pid");
        // Stands in for an app whose open task never resolves: connected, silent.
        let script = "import os, socket, time\n\
                      open(os.environ['PID_FILE'], 'w').write(str(os.getpid()))\n\
                      s = socket.socket(socket.AF_UNIX)\n\
                      s.connect(os.environ['GPUI_PILOT_SOCKET'])\n\
                      time.sleep(30)\n";
        let mut command = Command::new("/usr/bin/python3");
        command
            .args(["-c", script])
            .env("GPUI_PILOT_SOCKET", dir.socket())
            .env("PID_FILE", &pid_file);
        let quick = Timeouts {
            socket: Duration::from_secs(5),
            hello: Duration::from_millis(500),
        };
        let started = Instant::now();
        let Err(error) = start_host(command, &dir, params(&dir), PROTOCOL_VERSION, quick) else {
            panic!("a silent host launched");
        };
        assert_eq!(error.code(), ErrorCode::LaunchFailed);
        assert!(
            error.error.message.contains("stage hello: no reply within"),
            "{}",
            error.error.message
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        assert!(
            !Path::new(&format!("/proc/{}", pid.trim())).exists(),
            "the silent host was killed and reaped"
        );
    }

    fn params(dir: &LaunchDir) -> LaunchParams {
        LaunchParams::new(640.0, 400.0, 1.0, dir.data(), Vec::new())
    }

    fn section(binary: &str, args: &[&str]) -> ModeConfig {
        ModeConfig {
            binary: binary.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            ..ModeConfig::default()
        }
    }

    #[test]
    fn an_early_exit_puts_the_host_log_tail_in_the_message() {
        let parent = short_temp();
        let dir = LaunchDir::create(parent.path()).unwrap();
        let quick = Timeouts {
            socket: Duration::from_secs(2),
            hello: Duration::from_secs(1),
        };
        let section = section(
            "/bin/sh",
            &["-c", "echo 'bwrap: no source path' >&2; exit 1"],
        );
        let Err(error) = spawn_host(&section, Path::new("/"), &dir, params(&dir), &[], quick)
        else {
            panic!("launched");
        };
        assert!(
            error.error.message.contains("bwrap: no source path"),
            "{}",
            error.error.message
        );
    }

    #[test]
    fn a_replaced_executable_is_recognised_from_its_proc_path() {
        let gone = Path::new("/home/u/.cargo/bin/gpui-pilot (deleted)");
        assert!(exe_was_replaced(gone));
        assert!(exe_was_replaced(Path::new("/nonexistent/gpui-pilot")));
        assert!(!exe_was_replaced(Path::new("/bin/sh")));
    }

    #[test]
    fn a_host_that_never_connects_is_launch_failed() {
        let parent = short_temp();
        let root = Path::new("/");
        let quick = Timeouts {
            socket: Duration::from_millis(300),
            hello: Duration::from_secs(1),
        };
        let cases = [
            (section("/usr/bin/true", &[]), "exited before connecting"),
            (section("/usr/bin/sleep", &["5"]), "stage socket"),
            (section("/nonexistent/pilot", &[]), "cannot start"),
        ];
        for (section, expected) in cases {
            let dir = LaunchDir::create(parent.path()).unwrap();
            let started = Instant::now();
            let Err(error) = spawn_host(&section, root, &dir, params(&dir), &[], quick) else {
                panic!("{} launched", section.binary.display());
            };
            assert_eq!(error.code(), ErrorCode::LaunchFailed);
            assert!(
                error.error.message.contains(expected),
                "{}",
                error.error.message
            );
            assert!(error.details.contains_key("log_tail"));
            if dir.log().exists() {
                let mode = std::fs::metadata(dir.log()).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600);
            }
            assert!(started.elapsed() < Duration::from_secs(3));
        }
    }

    #[test]
    fn a_host_refusing_hello_passes_its_error_through() {
        let parent = short_temp();
        let dir = LaunchDir::create(parent.path()).unwrap();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        listener.set_nonblocking(true).unwrap();
        let socket = dir.socket();
        let fake = std::thread::spawn(move || {
            let stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let frame: gpui_pilot_protocol::ClientFrame =
                gpui_pilot_protocol::read_line(&mut reader)
                    .unwrap()
                    .unwrap();
            let error = gpui_pilot_protocol::PilotError::new(
                ErrorCode::ProtocolMismatch,
                "server speaks 1, host speaks 2",
            );
            let reply = gpui_pilot_protocol::BackendFrame::new(frame.id, Outcome::Err(error));
            gpui_pilot_protocol::write_line(&mut writer, &reply).unwrap();
        });
        let mut child = Command::new("/usr/bin/sleep").arg("5").spawn().unwrap();
        let outcome = connect(
            &listener,
            &mut child,
            params(&dir),
            PROTOCOL_VERSION,
            Timeouts::default(),
        );
        child.kill().unwrap();
        child.wait().unwrap();
        fake.join().unwrap();
        let Err(Connect::Refused(error)) = outcome else {
            panic!("expected the host's refusal");
        };
        assert_eq!(error.code, ErrorCode::ProtocolMismatch);
        let Mismatch::Refuse(passed) = classify_mismatch(ToolError::from(*error)) else {
            panic!("a refusal naming no version was retried");
        };
        assert_eq!(passed.error.message, "server speaks 1, host speaks 2");
    }

    #[test]
    fn dropping_a_process_group_kills_and_reaps_it_with_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let kid_file = dir.path().join("kid");
        let script = format!("sleep 60 & echo $! > {}; wait", kid_file.display());
        let child = Command::new("/bin/sh")
            .args(["-c", &script])
            .process_group(0)
            .spawn()
            .unwrap();
        let leader = child.id();
        let group = ProcessGroup::new(child);
        let deadline = Instant::now() + Duration::from_secs(5);
        let kid: u32 = loop {
            if let Some(pid) = std::fs::read_to_string(&kid_file)
                .ok()
                .and_then(|t| t.trim().parse().ok())
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "the child never started");
            std::thread::sleep(Duration::from_millis(10));
        };
        drop(group);
        // The leader was reaped by the drop: no /proc entry, not even a zombie.
        assert!(!Path::new(&format!("/proc/{leader}")).exists());
        let running = |pid: u32| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| !stat.contains(") Z ") && !stat.contains(") X "))
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while running(kid) {
            assert!(
                Instant::now() < deadline,
                "the group's other member survived"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn app_env_passes_plain_names_and_refuses_the_isolation_keys() {
        let env = BTreeMap::from([
            ("RUST_LOG".to_string(), "debug".to_string()),
            ("PILOT_DEMO_GREETING".to_string(), "hi".to_string()),
        ]);
        assert_eq!(
            app_env(&env).unwrap(),
            [
                ("PILOT_DEMO_GREETING".to_string(), "hi".to_string()),
                ("RUST_LOG".to_string(), "debug".to_string()),
            ]
        );
        for key in [
            "HOME",
            "TMPDIR",
            "GPUI_PILOT_SOCKET",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "AT_SPI_BUS_ADDRESS",
            "DBUS_SESSION_BUS_ADDRESS",
            "DBUS_SYSTEM_BUS_ADDRESS",
            "XDG_CONFIG_HOME",
            "XDG_RUNTIME_DIR",
            "",
            "A=B",
            "NUL\0",
        ] {
            let bad = BTreeMap::from([(key.to_string(), "x".to_string())]);
            assert_eq!(
                app_env(&bad).unwrap_err().code(),
                ErrorCode::InvalidArgument,
                "{key:?}"
            );
        }
        let nul = BTreeMap::from([("OK".to_string(), "a\0b".to_string())]);
        assert_eq!(
            app_env(&nul).unwrap_err().code(),
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn the_session_command_wraps_the_agent_in_the_sandbox() {
        let parent = short_temp();
        let dir = LaunchDir::create(parent.path()).unwrap();
        let section = ModeConfig {
            binary: "target/debug/demo".into(),
            args: vec!["--flag".into()],
            ..ModeConfig::default()
        };
        // A checked bind mounts its real source at the configured path and pins its inode.
        let mut fixtures = Bind::at("/srv/real", "/srv/fixtures");
        fixtures.writable = false;
        let binds = [Checked {
            bind: fixtures,
            pin: gpui_pilot_session::sandbox::Pinned::new("/srv/fixtures", 36, 7),
        }];
        let env = [("PILOT_DEMO_GREETING".to_owned(), "hi".to_owned())];
        let output = gpui_pilot_session::sandbox::Output::new(1280, 800, 1.5);
        let network = gpui_pilot_session::sandbox::Network::None;
        let command = session_command(
            &section,
            &binds,
            Path::new("/repo"),
            &dir,
            Path::new("/bin/gpui-pilot"),
            output,
            network,
            &[],
            &env,
        )
        .unwrap();
        assert_eq!(command.get_program(), "bwrap");
        let args: Vec<String> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let tail = [
            "/bin/gpui-pilot",
            "session-agent",
            "--env",
            "PILOT_DEMO_GREETING=hi",
            "--pin",
            "36:7:/srv/fixtures",
            "--",
            "/repo/target/debug/demo",
            "--flag",
        ];
        assert!(args.ends_with(&tail.map(String::from)), "{args:?}");
        let runs = |run: &[&str]| args.windows(run.len()).any(|w| w == run);
        assert!(runs(&["--ro-bind", "/bin/gpui-pilot", "/bin/gpui-pilot"]));
        assert!(runs(&[
            "--ro-bind",
            "/repo/target/debug/demo",
            "/repo/target/debug/demo"
        ]));
        assert!(
            runs(&["--ro-bind", "/srv/real", "/srv/fixtures"]),
            "{args:?}"
        );
        let pick_in = dir.pick_in().display().to_string();
        assert!(runs(&["--ro-bind", &pick_in, &pick_in]), "{args:?}");
        let pick_out = dir.pick_out().display().to_string();
        assert!(runs(&["--bind", &pick_out, &pick_out]), "{args:?}");
        assert!(dir.pick_in().is_dir() && dir.pick_out().is_dir());
        let envs: Vec<(String, Option<String>)> = command
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        let socket = dir.socket().display().to_string();
        assert!(
            envs.contains(&("GPUI_PILOT_SOCKET".into(), Some(socket))),
            "{envs:?}"
        );
        assert!(
            envs.iter()
                .all(|(k, _)| k != "DISPLAY" && k != "DBUS_SESSION_BUS_ADDRESS")
        );
        assert!(dir.path().join("session.conf").is_file(), "prepare ran");
    }
}

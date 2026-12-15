//! `gpui-pilot.toml`: how to build and launch an app's pilot binary.

use crate::error::ToolError;
use gpui_pilot_protocol::{ErrorCode, REFRESH_RATES_HZ};
use gpui_pilot_session::sandbox::{Bind, Pinned};
use rustix::fs::OFlags;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

pub(crate) const CONFIG_FILE: &str = "gpui-pilot.toml";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Headless,
    Session,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    headless: Option<ModeConfig>,
    session: Option<ModeConfig>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModeConfig {
    #[serde(default)]
    pub build: Vec<String>,
    pub binary: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub binds: Vec<String>,
    /// Session only: the network a launch gets when it names none.
    #[serde(default)]
    pub network: Option<crate::params::Network>,
    /// The refresh rate a launch gets when it names none, one of `REFRESH_RATES_HZ`.
    #[serde(default)]
    pub refresh_hz: Option<u32>,
}

impl Config {
    /// Reads and validates `root/gpui-pilot.toml`; every failure is `InvalidConfig`.
    pub fn load(root: &Path) -> Result<Config, ToolError> {
        let path = root.join(CONFIG_FILE);
        let invalid = |why: String| ToolError::new(ErrorCode::InvalidConfig, why);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| invalid(format!("cannot read {}: {e}", path.display())))?;
        let mut config: Config = toml::from_str(&text)
            .map_err(|e| invalid(format!("{} is invalid: {e}", path.display())))?;
        let sections = [
            (Mode::Headless, &config.headless),
            (Mode::Session, &config.session),
        ];
        for (mode, section) in sections.iter().filter_map(|(m, s)| Some((*m, s.as_ref()?))) {
            // Headless always shares the host network; session never does.
            match (mode, section.network) {
                (Mode::Headless, Some(_)) => {
                    return Err(invalid(
                        "[headless] network is not configurable; headless runs on the host network"
                            .into(),
                    ));
                }
                (Mode::Session, Some(crate::params::Network::Host)) => {
                    return Err(invalid(
                        "[session] network must be `none` or `pasta`, never `host`".into(),
                    ));
                }
                _ => {}
            }
            if let Some(hz) = section.refresh_hz
                && !REFRESH_RATES_HZ.contains(&hz)
            {
                let name = match mode {
                    Mode::Headless => "headless",
                    Mode::Session => "session",
                };
                return Err(invalid(format!(
                    "[{name}] refresh_hz must be one of {REFRESH_RATES_HZ:?}, not {hz}"
                )));
            }
            // A release build would not carry the pilot code path, so refuse it by any component.
            let is_release = section
                .binary
                .components()
                .any(|c| c == Component::Normal("release".as_ref()));
            if is_release {
                return Err(invalid(format!(
                    "binary {} is a release build; the pilot needs a debug build",
                    section.binary.display()
                )));
            }
        }
        // Relative binds become absolute here, so every later check and the sandbox see one form.
        for spec in [&mut config.headless, &mut config.session]
            .into_iter()
            .flatten()
            .flat_map(|section| &mut section.binds)
        {
            let absolute = absolute_bind(root, spec)
                .and_then(|absolute| check_bind(&absolute).map(|()| absolute))
                .map_err(|why| invalid(format!("bind {spec}: {why}")))?;
            *spec = absolute;
        }
        Ok(config)
    }

    /// The section for `mode`; `InvalidConfig` when the file has none.
    pub fn section(&self, mode: Mode) -> Result<&ModeConfig, ToolError> {
        let (section, name) = match mode {
            Mode::Headless => (&self.headless, "headless"),
            Mode::Session => (&self.session, "session"),
        };
        section.as_ref().ok_or_else(|| {
            ToolError::new(
                ErrorCode::InvalidConfig,
                format!("{CONFIG_FILE} has no [{name}] section"),
            )
        })
    }
}

/// Mounted over the sandbox's tmpfs, a bind at or under one of these would hand the app the
/// user's desktop sockets (bus, Wayland, X11, ICE) or another launch's private files.
const SHADOWED: [&str; 4] = ["/run", "/var/run", "/tmp/.X11-unix", "/tmp/.ICE-unix"];
/// Binding one of these whole would replace the sandbox's own view of it.
const WHOLE: [&str; 5] = ["/", "/tmp", "/proc", "/dev", "/sys"];

/// Refuses a bind (`path` or `path:rw`, mounted at the same place) that is relative, holds
/// `..`, or reaches the desktop session or a pilot root, lexically or through a symlink in the
/// source.
fn check_bind(spec: &str) -> Result<(), String> {
    check_bind_in(spec, &crate::launch::temp_root(std::env::var_os("TMPDIR")))
}

/// `check_bind` with `temp` as the server's temp root: session dirs sit in `/tmp`'s pilot root
/// and headless ones in `temp`'s, so a bind at, under or above either is refused.
fn check_bind_in(spec: &str, temp: &Path) -> Result<(), String> {
    let path = Path::new(spec.strip_suffix(":rw").unwrap_or(spec));
    if !path.is_absolute() {
        return Err("the path must be absolute".into());
    }
    if path.components().any(|c| c == Component::ParentDir) {
        return Err("the path must not hold `..`".into());
    }
    // `components` drops `.`, repeated and trailing slashes, which is the lexical normal form.
    let lexical: PathBuf = path.components().collect();
    let name = format!("gpui-pilot-{}", rustix::process::getuid().as_raw());
    let pilot_roots: Vec<PathBuf> = [Path::new("/tmp"), temp]
        .iter()
        .map(|dir| dir.join(&name).components().collect::<PathBuf>())
        .flat_map(|root| [resolved(&root), Some(root)])
        .flatten()
        .collect();
    let reaches = |path: &Path| {
        WHOLE.iter().any(|whole| path == Path::new(whole))
            || SHADOWED.iter().any(|root| path.starts_with(root))
            || pilot_roots
                .iter()
                .any(|root| path.starts_with(root) || root.starts_with(path))
    };
    if reaches(&lexical) || resolved(&lexical).is_some_and(|real| reaches(&real)) {
        return Err("it would expose the desktop session or the sandbox's own files".into());
    }
    Ok(())
}

/// `spec` with a relative path resolved against the project folder `root`; absolute specs pass
/// through. Err when a relative path holds `..` or its real path leaves the project, through a
/// symlink anywhere in it, dangling ones included.
fn absolute_bind(root: &Path, spec: &str) -> Result<String, String> {
    let (path, rw) = match spec.strip_suffix(":rw") {
        Some(path) => (Path::new(path), ":rw"),
        None => (Path::new(spec), ""),
    };
    if path.is_absolute() {
        return Ok(spec.to_owned());
    }
    if path.components().any(|c| c == Component::ParentDir) {
        return Err("the path must not hold `..`".into());
    }
    let project = std::fs::canonicalize(root)
        .map_err(|e| format!("cannot resolve the project folder: {e}"))?;
    let joined: PathBuf = project.join(path).components().collect();
    // `resolved` skips a dangling symlink as missing, so the shallowest missing ancestor must
    // not be one.
    let dangling = joined
        .ancestors()
        .take_while(|a| !a.exists())
        .last()
        .is_some_and(|missing| missing.symlink_metadata().is_ok());
    if dangling || !resolved(&joined).is_some_and(|real| real.starts_with(&project)) {
        return Err("it leaves the project through a symlink".into());
    }
    let joined = joined
        .to_str()
        .ok_or("the project folder's path is not UTF-8")?;
    Ok(format!("{joined}{rw}"))
}

/// A bind as checked: what bwrap mounts and the inode the agent expects at its dest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Checked {
    pub bind: Bind,
    pub pin: Pinned,
}

/// A writable bind for each arg that is an absolute path to an existing file or directory;
/// other args yield none. Err names the arg and why when `check_bind` or the stricter
/// agent-arg rules (`check_arg_path`) refuse it.
pub(crate) fn arg_binds(args: &[String]) -> Result<Vec<Checked>, String> {
    args.iter()
        .filter(|arg| Path::new(arg).is_absolute() && Path::new(arg).exists())
        .map(|arg| {
            let spec = format!("{arg}:rw");
            check_bind(&spec)
                .and_then(|()| check_arg_path(Path::new(arg)))
                .and_then(|()| pin_bind(&spec, BindFrom::Arg))
                .and_then(|checked| check_arg_path(&checked.bind.source).map(|()| checked))
                .map_err(|why| format!("launch arg {arg} cannot be bound: {why}"))
        })
        .collect()
}

/// Where a bind came from: agent-chosen args follow stricter rules than the config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BindFrom {
    Config,
    Arg,
}

/// `spec` (`path` or `path:rw`) fixed to the inode its path names now: bwrap mounts that
/// inode's real path, checked again by `check_bind`, at `path`, and the agent expects its
/// device and inode there. Err when the path cannot be opened or its real path is refused,
/// and for an arg when the inode is a socket or a device.
pub(crate) fn pin_bind(spec: &str, from: BindFrom) -> Result<Checked, String> {
    let (path, writable) = match spec.strip_suffix(":rw") {
        Some(path) => (path, true),
        None => (spec, false),
    };
    // One O_PATH descriptor names a single inode, so its stat and its real path agree even
    // when the path is swapped meanwhile.
    let fd = rustix::fs::open(
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|e| format!("cannot open it: {e}"))?;
    let real = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))
        .map_err(|e| format!("cannot resolve it: {e}"))?;
    let meta = std::fs::File::from(fd)
        .metadata()
        .map_err(|e| format!("cannot read it: {e}"))?;
    // The type comes from the pinned inode itself, so no later swap of the path can hide it;
    // the path checks in `check_arg_path` stay as a backstop.
    let kind = meta.file_type();
    if from == BindFrom::Arg {
        if kind.is_socket() {
            return Err("it is a Unix socket".into());
        }
        if kind.is_char_device() || kind.is_block_device() {
            return Err("it is a device or kernel interface".into());
        }
    }
    let real_spec = real.to_str().ok_or("its real path is not UTF-8")?;
    check_bind(real_spec)?;
    let mut bind = Bind::at(&real, path);
    bind.writable = writable;
    Ok(Checked {
        bind,
        pin: Pinned::new(path, meta.dev(), meta.ino()),
    })
}

/// Kernel interfaces an agent-chosen arg must never bind, lexically or once resolved.
const KERNEL: [&str; 3] = ["/dev", "/proc", "/sys"];

/// Agent args are stricter than config binds: no kernel interfaces, no Unix socket, and no
/// folder holding one directly (`/tmp/tmux-<uid>`, `/tmp/ssh-*`); nested sockets are not scanned.
fn check_arg_path(path: &Path) -> Result<(), String> {
    let kernel = |p: &Path| KERNEL.iter().any(|root| p.starts_with(root));
    let lexical: PathBuf = path.components().collect();
    let real = std::fs::canonicalize(path).map_err(|e| format!("cannot resolve it: {e}"))?;
    if kernel(&lexical) || kernel(&real) {
        return Err("it is a device or kernel interface".into());
    }
    let socket = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.file_type().is_socket());
    if socket(&real) {
        return Err("it is a Unix socket".into());
    }
    // Never race-free: a socket can be made inside the folder after it is mounted.
    if real.is_dir() {
        let entries = std::fs::read_dir(&real).map_err(|e| format!("cannot list it: {e}"))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot list it: {e}"))?;
            if entry.file_type().is_ok_and(|t| t.is_socket()) {
                return Err("it holds a Unix socket".into());
            }
        }
    }
    Ok(())
}

/// `path` with its deepest existing ancestor canonicalized, so a symlink anywhere in it is
/// followed even when the leaf does not exist yet.
fn resolved(path: &Path) -> Option<PathBuf> {
    let existing = path.ancestors().find(|a| a.exists())?;
    let rest = path.strip_prefix(existing).ok()?;
    Some(std::fs::canonicalize(existing).ok()?.join(rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> Result<Config, ToolError> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(CONFIG_FILE), text).unwrap();
        Config::load(dir.path())
    }

    #[test]
    fn reads_both_sections_with_defaults() {
        let config = load(concat!(
            "[headless]\n",
            "build = [\"cargo\", \"build\", \"--manifest-path\", \"tools/demo-pilot/Cargo.toml\"]\n",
            "binary = \"tools/demo-pilot/target/debug/demo-pilot\"\n",
            "[session]\n",
            "binary = \"target/debug/demo\"\n",
            "binds = [\"/srv/fixtures:rw\"]\n",
        ))
        .unwrap();
        let headless = config.section(Mode::Headless).unwrap();
        assert_eq!(headless.build.len(), 4);
        assert_eq!(
            headless.binary,
            PathBuf::from("tools/demo-pilot/target/debug/demo-pilot")
        );
        assert!(headless.args.is_empty());
        let session = config.section(Mode::Session).unwrap();
        assert!(session.build.is_empty());
        assert_eq!(session.binds, ["/srv/fixtures:rw"]);
    }

    #[test]
    fn session_network_defaults_and_headless_network_is_refused() {
        let config = load("[session]\nbinary = \"b\"\nnetwork = \"pasta\"\n").unwrap();
        assert_eq!(
            config.section(Mode::Session).unwrap().network,
            Some(crate::params::Network::Pasta)
        );
        for text in [
            "[headless]\nbinary = \"b\"\nnetwork = \"none\"\n",
            "[session]\nbinary = \"b\"\nnetwork = \"host\"\n",
        ] {
            assert_eq!(
                load(text).unwrap_err().code(),
                ErrorCode::InvalidConfig,
                "{text}"
            );
        }
    }

    #[test]
    fn refresh_hz_is_one_of_the_measured_rates_per_mode() {
        let config = load("[headless]\nbinary = \"b\"\nrefresh_hz = 60\n[session]\nbinary = \"b\"\nrefresh_hz = 240\n").unwrap();
        assert_eq!(config.section(Mode::Headless).unwrap().refresh_hz, Some(60));
        assert_eq!(config.section(Mode::Session).unwrap().refresh_hz, Some(240));
        let plain = load("[session]\nbinary = \"b\"\n").unwrap();
        assert_eq!(plain.section(Mode::Session).unwrap().refresh_hz, None);
        for bad in [0, 59, 75, 144_000] {
            let error =
                load(&format!("[headless]\nbinary = \"b\"\nrefresh_hz = {bad}\n")).unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidConfig, "{bad}");
            assert!(
                error.error.message.contains("refresh_hz"),
                "{bad}: {}",
                error.error.message
            );
        }
    }

    #[test]
    fn a_missing_file_section_or_unknown_key_is_invalid_config() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            Config::load(dir.path()).unwrap_err().code(),
            ErrorCode::InvalidConfig
        );
        let only_session = load("[session]\nbinary = \"target/debug/demo\"\n").unwrap();
        assert_eq!(
            only_session.section(Mode::Headless).unwrap_err().code(),
            ErrorCode::InvalidConfig
        );
        let typo = load("[headless]\nbinary = \"x\"\nbuidl = []\n");
        assert_eq!(typo.unwrap_err().code(), ErrorCode::InvalidConfig);
    }

    #[test]
    fn a_release_binary_is_refused() {
        for binary in [
            "target/release/demo",
            "/abs/target/x86_64-unknown-linux-gnu/release/demo",
        ] {
            let error = load(&format!("[headless]\nbinary = \"{binary}\"\n")).unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidConfig, "{binary}");
            assert!(
                error.error.message.contains("release"),
                "{}",
                error.error.message
            );
        }
        assert!(load("[headless]\nbinary = \"target/debug/release-notes\"\n").is_ok());
    }

    fn bind(spec: &str) -> Result<Config, ToolError> {
        load(&format!(
            "[session]\nbinary = \"target/debug/demo\"\nbinds = [{spec:?}]\n"
        ))
    }

    #[test]
    fn binds_that_reach_the_desktop_session_are_refused_by_name() {
        let uid = rustix::process::getuid().as_raw();
        let links = tempfile::tempdir().unwrap();
        let link = links.path().join("bus");
        std::os::unix::fs::symlink("/run", &link).unwrap();
        let refused = [
            "/srv/../run/user".to_owned(),
            "/".to_owned(),
            "/tmp".to_owned(),
            "/tmp/".to_owned(),
            "/proc".to_owned(),
            "/dev".to_owned(),
            "/sys".to_owned(),
            "/run".to_owned(),
            format!("/run/user/{uid}"),
            format!("/run/user/{uid}/wayland-0:rw"),
            "/var/run".to_owned(),
            "/var/run/dbus/system_bus_socket".to_owned(),
            "/tmp/.X11-unix".to_owned(),
            "/tmp/.X11-unix/X0".to_owned(),
            "//tmp/./.X11-unix/X0".to_owned(),
            "/tmp/.ICE-unix/1234".to_owned(),
            format!("/tmp/gpui-pilot-{uid}"),
            format!("/tmp/gpui-pilot-{uid}/abc/run"),
            link.display().to_string(),
            format!("{}/user", link.display()),
        ];
        for spec in refused {
            let error = bind(&spec).unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidConfig, "{spec}");
            assert!(
                error.error.message.contains(&spec),
                "{}",
                error.error.message
            );
        }
        let config = bind("/srv/fixtures:rw").unwrap();
        assert_eq!(
            config.section(Mode::Session).unwrap().binds,
            ["/srv/fixtures:rw"]
        );
        assert!(bind("/tmp/fixtures").is_ok());
    }

    #[test]
    fn binds_that_reach_the_pilot_root_under_tmpdir_are_refused() {
        let outer = tempfile::tempdir().unwrap();
        let temp = outer.path().join("tmp");
        let root = temp.join(format!("gpui-pilot-{}", rustix::process::getuid().as_raw()));
        let sibling = outer.path().join("fixtures");
        for dir in [&root, &sibling] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for path in [
            &root,
            &root.join("gp-abc/run"),
            &temp,
            &outer.path().to_owned(),
        ] {
            for spec in [path.display().to_string(), format!("{}:rw", path.display())] {
                assert!(check_bind_in(&spec, &temp).is_err(), "{spec}");
            }
        }
        assert!(check_bind_in(&sibling.display().to_string(), &temp).is_ok());
        // A TMPDIR reached through a symlink guards its real pilot root too.
        let link = outer.path().join("link");
        std::os::unix::fs::symlink(&temp, &link).unwrap();
        assert!(check_bind_in(&root.display().to_string(), &link).is_err());
        assert!(check_bind_in(&temp.display().to_string(), &link).is_err());
    }

    /// Loads `binds` from a config in a fresh project dir; returns the dir's real path too.
    fn project_binds(
        setup: impl FnOnce(&Path),
        binds: &[&str],
    ) -> (PathBuf, Result<Vec<String>, ToolError>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        setup(dir.path());
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            format!("[session]\nbinary = \"b\"\nbinds = {binds:?}\n"),
        )
        .unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        let binds =
            Config::load(dir.path()).map(|c| c.section(Mode::Session).unwrap().binds.clone());
        (real, binds, dir)
    }

    #[test]
    fn relative_binds_resolve_against_the_project() {
        let (real, binds, _dir) = project_binds(
            |dir| {
                std::fs::create_dir(dir.join("assets")).unwrap();
                std::os::unix::fs::symlink("assets", dir.join("inside")).unwrap();
            },
            &["assets", "./fixtures/db:rw", "inside"],
        );
        assert_eq!(
            binds.unwrap(),
            [
                format!("{}/assets", real.display()),
                format!("{}/fixtures/db:rw", real.display()),
                format!("{}/inside", real.display()),
            ]
        );
    }

    #[test]
    fn relative_binds_with_parent_dirs_are_refused() {
        for spec in ["../outside", "assets/../../outside", "assets/..:rw"] {
            let (_, binds, _dir) = project_binds(|_| {}, &[spec]);
            let error = binds.unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidConfig, "{spec}");
            assert!(
                error.error.message.contains(spec) && error.error.message.contains("`..`"),
                "{}",
                error.error.message
            );
        }
    }

    #[test]
    fn relative_binds_that_leave_the_project_through_a_symlink_are_refused() {
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().to_path_buf();
        for spec in ["out", "out/sub:rw", "run", "run/user", "gone/sub"] {
            let target = target.clone();
            let (_, binds, _dir) = project_binds(
                |dir| {
                    std::os::unix::fs::symlink(&target, dir.join("out")).unwrap();
                    std::os::unix::fs::symlink("/run", dir.join("run")).unwrap();
                    std::os::unix::fs::symlink("/run/gpui-pilot-none", dir.join("gone")).unwrap();
                },
                &[spec],
            );
            let error = binds.unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidConfig, "{spec}");
            assert!(
                error.error.message.contains(spec) && error.error.message.contains("project"),
                "{}",
                error.error.message
            );
        }
    }

    #[test]
    fn arg_binds_take_existing_absolute_paths_and_refuse_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.yml");
        std::fs::write(&file, "x").unwrap();
        let args: Vec<String> = [
            "--flag".to_owned(),
            "relative/path".to_owned(),
            "http://127.0.0.1:1/".to_owned(),
            "/nonexistent/gpui-pilot-p8".to_owned(),
            dir.path().display().to_string(),
            file.display().to_string(),
        ]
        .into();
        let dests: Vec<PathBuf> = arg_binds(&args)
            .unwrap()
            .into_iter()
            .map(|checked| checked.bind.dest)
            .collect();
        assert_eq!(dests, vec![dir.path().to_owned(), file]);
        let uid = rustix::process::getuid().as_raw();
        let mut refused_paths = vec!["/".to_owned(), "/tmp".to_owned(), "/run".to_owned()];
        let user_run = format!("/run/user/{uid}");
        if Path::new(&user_run).exists() {
            refused_paths.push(user_run);
        }
        for refused in refused_paths {
            let error = arg_binds(std::slice::from_ref(&refused)).unwrap_err();
            assert!(error.contains(&refused), "{error}");
        }
    }

    #[test]
    fn arg_binds_refuse_devices_proc_and_unix_sockets() {
        let links = tempfile::tempdir().unwrap();
        let link = links.path().join("null");
        std::os::unix::fs::symlink("/dev/null", &link).unwrap();
        let sockets = tempfile::tempdir().unwrap();
        let socket = sockets.path().join("agent.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        for refused in [
            "/dev/null".to_owned(),
            "/proc/self".to_owned(),
            link.display().to_string(),
            socket.display().to_string(),
            sockets.path().display().to_string(),
        ] {
            let error = arg_binds(std::slice::from_ref(&refused)).unwrap_err();
            assert!(error.contains(&refused), "{error}");
        }
        let plain = tempfile::tempdir().unwrap();
        std::fs::write(plain.path().join("a.yml"), "x").unwrap();
        let arg = plain.path().display().to_string();
        let checked = arg_binds(std::slice::from_ref(&arg)).unwrap();
        assert_eq!(checked.len(), 1);
        assert_eq!(checked[0].bind.dest, plain.path());
    }

    #[test]
    fn an_arg_pin_refuses_a_socket_by_its_descriptor() {
        let sockets = tempfile::tempdir().unwrap();
        let socket = sockets.path().join("agent.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        // The pin is the last word: a path check that saw a plain file must not let it through.
        let spec = format!("{}:rw", socket.display());
        let error = pin_bind(&spec, BindFrom::Arg).unwrap_err();
        assert!(error.contains("Unix socket"), "{error}");
        assert!(
            pin_bind(&spec, BindFrom::Config).is_ok(),
            "config binds keep their rules"
        );
    }

    #[test]
    fn arg_binds_mount_the_canonical_source_at_the_args_own_path() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let file = real.join("a.yml");
        std::fs::write(&file, "x").unwrap();
        let args = [link.display().to_string(), file.display().to_string()];
        let checked = arg_binds(&args).unwrap();
        let canonical = std::fs::canonicalize(&real).unwrap();
        let stat = |path: &Path| {
            let meta = std::fs::metadata(path).unwrap();
            (meta.dev(), meta.ino())
        };
        // The app's argv names `link`, so it stays the dest; bwrap mounts the checked target.
        assert_eq!(
            checked[0].bind,
            Bind::at(&canonical, &link),
            "a symlinked arg binds its target"
        );
        let (dev, ino) = stat(&real);
        assert_eq!(checked[0].pin, Pinned::new(&link, dev, ino));
        assert_eq!(checked[1].bind, Bind::at(canonical.join("a.yml"), &file));
        let (dev, ino) = stat(&file);
        assert_eq!(checked[1].pin, Pinned::new(&file, dev, ino));
    }
}

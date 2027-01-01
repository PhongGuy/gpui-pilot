# gpui-pilot

gpui-pilot lets an AI coding agent run a real [GPUI](https://www.gpui.rs) desktop app and use it the way a person would: take screenshots, read the element tree, click, type, press keys, scroll, drag, and answer dialogs and file pickers. It is an MCP server, so any agent that speaks the Model Context Protocol can use it.

The point is to let an agent check its own UI work. After changing a view, the agent launches the app, looks at it, drives it through the change and confirms the result, without a person watching and without touching the person's desktop. The app runs either headless (no display at all) or inside a private, sandboxed desktop session that the user never sees.

It targets apps built on [gpui-kit](https://crates.io/crates/gpui-kit) and runs on Linux.

## How it works

```
 agent (MCP client)
      |  MCP over stdio
      v
 gpui-pilot  (the server: reads gpui-pilot.toml, builds and launches the app)
      |  JSON lines over a Unix socket, protocol version 16
      +--> headless: your pilot binary, which runs the app on gpui-pilot-host
      +--> session:  your normal app binary, in a private KWin session inside a bwrap sandbox
```

There are two parts:

- **The server**, the `gpui-pilot` binary. An agent starts it as `gpui-pilot mcp` and talks MCP to it over stdin and stdout. It reads `gpui-pilot.toml` from its working directory, runs the configured build command, launches the app, and turns each tool call into a request to the app. It runs one app at a time.
- **The host**, the `gpui-pilot-host` crate. An app embeds it in a small extra binary for headless mode. The host runs the app on its own GPUI platform: windows have no surface, every frame is rendered offscreen on the GPU, and input arrives as GPUI events. It answers the server's requests (element tree, input, screenshots, prompts) over the socket.

### Headless mode

The server starts your pilot binary (the one that calls `gpui_pilot_host::run`) as a child process. The app never connects to a display server: it gets no `DISPLAY` or `WAYLAND_DISPLAY`, its environment is cleared down to `PATH`, `LANG`, `RUST_LOG` and `RUST_BACKTRACE` (plus any `env` the launch passes), and it gets a private `HOME`, `XDG_*` directories and `TMPDIR` under `/tmp/gpui-pilot-<uid>/`. The host also points both D-Bus addresses at a socket that does not exist, so nothing in the process (the GPU driver, portal queries) reaches the user's session or system bus.

The window and `cx.window_appearance()` both report the launch's `appearance`, `dark` unless `launch` asks for `light`, and it does not change while the app runs. Before v0.10.0 a default launch's window reported dark but `cx.window_appearance()` reported light; since v0.10.0 both report dark.

Headless mode shares the host's network. It is fast, needs no desktop, and is the mode to use for most checks.

The headless tree lists the elements an app registers for tests. Since gpui-kit 1.0.0 the kit registers the rows of an open `Select` or `ComboBox` itself, with role `ListItem` and the row's text as its name, so target one by role and name, which works in both modes:

```json
{"target": {"role": "ListItem", "name": "green"}}
```

The row's own id is the kit's internal index form and may change between kit versions, so do not target it. The tree also lists `ListItem` rows nobody registers, such as non-clickable kit `Breadcrumb` items or an app's own `div().id(..).role(Role::ListItem)` rows without `.test_support()`, which it reads from GPUI's accessibility tree:

- **Ids:** each such row's path ends in `a11y-listitem-<n>`, numbered in drawn order. When its list has no registered id, the path also has an `a11y-list-<k>` segment before that. Pass the whole path as an `id` target to click one.
- **Lifetime:** an id is valid for the tree that showed it; scrolling or filtering renumbers the rows.
- **Names:** these rows carry no names. A registered row always takes precedence, so a row is never listed twice.

Since v0.16.1 it lists live regions the same way: a kit `LiveRegion`, or any element that marks its accessibility node polite or assertive, registers nothing, so the headless tree reads it from GPUI's accessibility tree. Its path is the nearest registered ancestor's path plus `a11y-live-<n>`, numbered in drawn order under that ancestor, and like the rows above it is valid only for the tree that showed it. It keeps its own role (`Status` for a kit `LiveRegion`) and carries its text as both name and value; empty text gives neither. Pass its role and text as a `wait` target to wait for the text to appear, or add `"gone": true` to wait for it to go:

```json
{"target": {"role": "Status", "name": "Saved 3 files"}}
```

Session mode reads the region through AT-SPI as role `StatusBar`, with its text as the name and no value, so target `{"role": "StatusBar", "name": "Saved 3 files"}` there.

It also lists canvas shapes: the synthetic accessibility leaves an app publishes for what it draws on a canvas, such as the boxes of a diagram. GPUI only knows what an element tree says, so the app pushes one leaf per shape, bottom to top, from a div that has an id and a role:

```rust
div().id("board").test_support().role(Role::Canvas)
    .a11y_synthetic_children(move |b| for s in &shapes {
        let mut n = accesskit::Node::new(s.role);
        n.set_author_id(s.id.clone());
        n.set_label(s.label.clone());
        n.set_selected(s.selected);
        n.set_bounds(s.device_rect); // device pixels, relative to the window
        b.push_child(b.synthetic_node_id(&s.id), n);
    })
    .child(canvas(..))
```

- **Rows:** a shape's path is `[.., <board>, <author id>]`, and its row carries role, name (the label), selected state and bounds, and `description` when the app calls `n.set_description(..)` (headless since v0.15.7, session mode from v0.16.2). Click, drag, hover, scroll and `wait` take it as an `id` target like any other element.
- **Covered shapes:** a click on a shape that a later sibling covers lands on its nearest uncovered point, or is `Occluded` with the cover as `hit`. This holds in both modes; in session mode a shape outside its board with no free point is `Occluded` without a `hit`.
- **Limits:** the push order must match the app's own hit test, or the reported `hit` is wrong. A cached board view that is not re-rendered lists no shapes.
- **Session mode:** shapes are listed there too, by their author id as the element's `id`, with AT-SPI role names (`Panel` where headless says `Group`). The board's clip is honoured by moving the click inside the board. Cover and clip handling in session needs `.role(Role::Canvas)` on the board (headless does not); without it session lists the shapes and clicks their centres.

### Session mode

The server starts your normal debug app binary inside a private KDE session: a `kwin_wayland` compositor on a virtual output, its own D-Bus session bus, the AT-SPI accessibility registry and the KDE file dialog portal, all inside a `bwrap` sandbox. The sandbox has its own PID and IPC namespaces, a fresh `/tmp`, `/run` and `/run/user`, read-only `/usr`, `/etc` and `/sys`, and access to the GPU devices. Before the app starts, the server checks that the user's session bus and X11 sockets cannot be reached from inside, and refuses to run if they can.

The element tree comes from AT-SPI, screenshots from KWin, and input from KWin's emulated input. This mode exercises the real Wayland path: real window placement, the real KDE file dialog (`pick_file`) and the real clipboard.

Scrolling by pixels is approximate in session mode. The only scroll that reaches a GPUI app through KWin is the mouse wheel, and GPUI turns a notch into 3 lines of the scrolled element's line height. So `dx`/`dy` are sent as lines, assuming 20 px lines (60 px per notch). That is exact where lines are 20 px, and elements with other line heights scroll in proportion: GPUI's default text moves about 1.3 times as far. Use `notches` when the test needs exact wheel behaviour. Headless mode scrolls by exact pixels.

The network in session mode is `none` by default: no network at all. With `pasta`, the app gets a user-mode network stack, and `launch {"host_ports": [8080]}` lets it reach a server on the host's `127.0.0.1:8080` and nothing else on the host's loopback. Only the host's loopback is limited that way: with `pasta` the app has full outbound network access, including the host's own addresses other than loopback, so use `none` when the app must not reach the network.

Host files are made visible inside the sandbox with `binds` in the config. Launch `args` that are absolute paths to existing files or folders are bound read-write at the same path, except device and kernel paths, Unix sockets, and anything that would expose the desktop session. Each bound path is checked again just before the sandbox starts and is pinned to the file it named then; one that changed in between fails `launch` (since v0.14.3).

The sandbox holds only the launch's own folder, the app binary itself, the gpui-pilot binary and these binds; the project root and the binary's folder are not there. The app starts in its launch's data folder under `/tmp/gpui-pilot-<uid>/`, so a relative path in the app or in a launch `env` value resolves there, not in the project. A path that climbs out through `..` from a folder that is not bound, such as `env!("CARGO_MANIFEST_DIR")` joined with `../../assets`, fails even when `assets` is bound, because every folder along the path must exist. Give the app an absolute path through `env` (`launch {"mode": "session", "env": {"MY_ASSETS": "/home/me/app/assets"}}`), normalise the path when the app is built, or embed the files.

### Protocol version

The server and host agree on a protocol version in their first message. This release speaks protocol 16. The server still launches hosts back to protocol 7: it retries at the version the host names and answers `Unsupported` for the features an older host lacks (`compose` needs 16, `hold` and `release` on `key` need 15, `hold` on `drag` and its continuation need 14, `appearance: light` on `launch` and `fail` on `pick_file` need 13, `a11y` on `frames` 12, `resize` 11, `drop` 10, a right or middle `drag` 9, `modifiers` on `click` and `drag` 8). To use a newer feature, move the app's `gpui-pilot-host` to the matching tag and rebuild the pilot binary.

Releases are git tags with a semver version, for example `v0.12.0`. Each release's host is built against one gpui-kit version: v0.1.0 against gpui-kit 0.7.1, v0.2.0 and v0.3.0 against 0.9.0, v0.3.1 to v0.5.0 against 0.9.1, v0.6.0 against 0.10.0, v0.7.0 to v0.10.0 against 0.11.0, v0.11.0 to v0.14.3 against 0.12.0, v0.15.0 to v0.15.13 against 0.13.0, v0.16.0 to v0.16.2 against 1.0.0, the first kit on the official `gpui` crates instead of the `gpui-pre` fork, v0.17.0 and v0.17.1 against 1.1.0, and v0.18.0 against 1.2.0. A move to a new gpui-kit is a minor version, since the app has to move with it. v0.1.0 to v0.8.1 speak protocol 11, v0.9.0 to v0.9.6 speak 12, v0.10.0 and v0.11.0 speak 13, v0.12.0 and v0.12.1 speak 14, v0.13.0 speaks 15, and v0.14.0 to v0.18.0 speak 16. The server launches hosts back to protocol 7, so the newest installed server drives apps pinned to any of these tags; an older server cannot drive a newer host. A host newer than the server is refused with `ProtocolMismatch`; since v0.9.5 its message tells you to restart (reconnect) the MCP server or install the host's tag, while an older server passes on the host's own refusal, which only names both versions. A host older than protocol 7 is refused with `ProtocolMismatch` telling you to move the app's `gpui-pilot-host` to a newer tag.

## Requirements

- Linux. The host builds on GPUI's Linux platform, and the server uses Unix sockets and Linux namespaces. macOS and Windows are not supported.
- Rust 1.100 or newer (the workspace `rust-version`).
- A GPU that GPUI's wgpu renderer can use, plus the system libraries GPUI needs on Linux. Headless mode renders on the GPU even with no display.
- An app on gpui-kit 1.2.0, the version the host pins (or an older host tag for an older gpui-kit; see above).
- For session mode, also:
  - `bwrap` (bubblewrap), with unprivileged user namespaces enabled;
  - `kwin_wayland` (KDE Plasma 6) and `dbus-run-session`;
  - `/usr/lib/at-spi2-registryd`, `/usr/lib/at-spi-bus-launcher` and `/usr/share/dbus-1/session.conf`;
  - `pasta` (from passt), only when the network is `pasta`;
  - `xdg-desktop-portal` with the KDE backend, for `pick_file`.

  The server checks all but the portal before each session launch and names the first one missing (`EnvironmentMissing`). It looks for the programs in `/usr/bin` only, the `PATH` the sandbox runs with (since v0.15.6), so one installed elsewhere counts as missing. The AT-SPI paths are fixed; a distribution that installs those binaries elsewhere is not handled yet.

## Install the server

```sh
cargo install --locked --git https://github.com/PhongGuy/gpui-pilot --tag v0.18.0 gpui-pilot
```

This installs `gpui-pilot` into `~/.cargo/bin`. `gpui-pilot mcp` (or `gpui-pilot` with no argument) serves MCP over stdio, and `gpui-pilot --version` prints the installed version.

## Add the server to an agent

The server reads `gpui-pilot.toml` from its working directory, so start it from the app's project root.

### Claude Code

Add a `.mcp.json` at the project root:

```json
{
  "mcpServers": {
    "gpui-pilot": {
      "command": "gpui-pilot",
      "args": ["mcp"]
    }
  }
}
```

Or let Claude Code write it:

```sh
claude mcp add --scope project gpui-pilot -- gpui-pilot mcp
```

Without `--scope project`, the entry is kept to you (the `local` scope) instead of going into `.mcp.json`.

### Other MCP clients

Any client that launches stdio servers works. Give it the command `gpui-pilot` with the argument `mcp`, and the project root as the working directory. Most clients take the same shape:

```json
{
  "mcpServers": {
    "gpui-pilot": { "command": "gpui-pilot", "args": ["mcp"] }
  }
}
```

`launch` runs the build command first, which can take a while on a cold build. If your client has a per-call timeout, build once by hand first or raise the timeout.

## Add it to a GPUI app

### Headless: a pilot binary

`gpui-pilot-host` is debug-only: it turns on gpui-kit's `test-support` feature and refuses to compile in a release profile. To keep that feature out of your real app's build, put the pilot binary in a small crate of its own, for example `tools/my-app-pilot/`, with its own `[workspace]` so cargo does not merge its features into your workspace:

```toml
[package]
name = "my-app-pilot"
version = "0.1.0"
edition = "2024"
publish = false

# Its own workspace root, so its features never reach the app's workspace.
[workspace]

[dependencies]
my-app = { path = "../../crates/my-app" }
gpui-kit = "=1.2.0"
gpui-pilot-host = { git = "https://github.com/PhongGuy/gpui-pilot", tag = "v0.18.0" }
anyhow = "1"

# Optional: optimised dependencies make the app much faster under the pilot.
[profile.dev.package."*"]
opt-level = 1
```

The binary implements `PilotApp` and hands it to `run`:

```rust
use std::process::ExitCode;
use std::sync::Arc;

use gpui_kit::{AnyWindowHandle, App, AssetSource, Task};
use gpui_pilot_host::{Launch, PilotApp};

struct MyApp;

impl PilotApp for MyApp {
    // The app's assets (icons, fonts), or None.
    fn assets(&self) -> Option<Arc<dyn AssetSource>> {
        Some(Arc::new(gpui_kit::assets::AllAssets))
    }

    // Global setup, as the app's own main does before opening a window.
    fn init(&self, cx: &mut App) {
        gpui_kit::init(cx);
        my_app::init(cx);
    }

    // Open the main window and return its open task; the pilot decides its size and scale.
    fn open(&self, launch: Launch, cx: &mut App) -> Task<anyhow::Result<AnyWindowHandle>> {
        my_app::open_main_window(launch.args, cx)
    }
}

fn main() -> ExitCode {
    // First thing in main: run refuses to start once the process has other threads.
    gpui_pilot_host::run(MyApp)
}
```

`my_app::init` and `my_app::open_main_window` stand for your app's own setup and window code. `Launch` carries:

- `args`: the config's `args` followed by the `args` of the `launch` call;
- `data_dir`: a private directory for this launch;
- `size` and `scale`: the window size in logical pixels and the display scale;
- `reused`: true when the agent relaunched on kept data (`launch {"keep_data": true}`), so the app should restore what it saved instead of seeding fresh state.

GPUI opens windows asynchronously since gpui-kit 0.13.0, so `open` returns the window's open task. The host awaits it before its first reply, so work the app does before opening counts toward launch. An `Err`, or a handle to a window that is not open, fails `launch` with `LaunchFailed`. The server's 30 s `Hello` deadline also covers the app's window open, so an open that never resolves fails `launch` with `LaunchFailed` when it expires. Open the main window first: the returned handle is checked once at launch, and later requests drive the first open window. An app on the kit's `Root` can use `gpui_kit::open_window`, which resolves to `(AnyWindowHandle, Entity<V>)`; return the handle from it as the "after" example shows.

Porting an app from v0.14.x (gpui-kit 0.12.0) to v0.15.0 (gpui-kit 0.13.0):

```rust
// Before (v0.14.x, gpui-kit 0.12.0)
fn open(&self, launch: &Launch, cx: &mut App) -> anyhow::Result<()> {
    my_app::open_main_window(&launch.args, cx)
}
// After (v0.15.0, gpui-kit 0.13.0): return the window's open task
fn open(&self, launch: Launch, cx: &mut App) -> Task<anyhow::Result<AnyWindowHandle>> {
    my_app::open_main_window(launch.args, cx)
}
// On the kit's Root: keep the handle from `gpui_kit::open_window`'s (handle, view)
fn open(&self, launch: Launch, cx: &mut App) -> Task<anyhow::Result<AnyWindowHandle>> {
    let open = gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
        my_app::main_view(launch.args, window, cx)
    });
    cx.spawn(async move |_| Ok(open.await?.0))
}
```

Porting an app from v0.15.x (gpui-kit 0.13.0) to v0.16.0 (gpui-kit 1.0.0): gpui-kit 1.0.0 builds on the official `gpui` 0.3 crates instead of the `gpui-pre` fork, and `PilotApp` and `run` are unchanged. In the pilot package, set `gpui-kit = "=1.0.0"` and the host's tag. If the app or the pilot package names GPUI crates itself, rename them: `gpui-pre` is `gpui`, `gpui-pre-platform` is `gpui_platform`, `gpui-pre-linux` is `gpui_platform_linux`, `gpui-pre-wgpu` is `gpui_renderer_wgpu` and `gpui-pre-scheduler` is `gpui_scheduler`. Rename them in profile overrides too: a `[profile.dev.package.gpui-pre]` or `[profile.test.package.gpui-pre]` left on the old name still builds but no longer applies, so check with `cargo build -v` that `gpui` gets the `opt-level` you set. GPUI's `ZED_*` environment variables are now `GPUI_*` (`GPUI_HEADLESS`, `GPUI_DEVICE_ID`, `GPUI_FONTS_*`); the pilot reads none of them. Kit `Select` and `ComboBox` rows now come from the kit, named, instead of as unnamed `a11y-listitem-<n>` rows: a test that clicked `a11y-listitem-2` now targets `{"role": "ListItem", "name": "green"}`. Log filters move with the crates: GPUI's Linux platform logs under `gpui_platform_linux` and its renderer under `gpui_renderer_wgpu`.

Porting an app from v0.17.x (gpui-kit 1.1.0) to v0.18.0 (gpui-kit 1.2.0): set `gpui-kit = "=1.2.0"` and the host's tag; `gpui` stays 0.3.0 and nothing in `PilotApp` or `run` changes. The kit changes what some keys do, so a test that sends them may need an update:

- Enter in a confirm `AlertDialog` with a primary OK button now confirms, where it used to cancel.
- `key` with a lone `alt` or `f10` moves the focus to the app's `AppMenuBar`. A click, scroll or drag with `alt` does not.
- A `ToggleGroup` or `Rating` is one Tab stop, with arrow keys inside it.
- A menu opens with its checked item highlighted, so Enter right after opening picks that item.

Porting an app from v0.16.x (gpui-kit 1.0.0) to v0.17.0 (gpui-kit 1.1.0): set `gpui-kit = "=1.1.0"` and the host's tag; `gpui` stays 0.3.0 and nothing in `PilotApp` or `run` changes. The kit changes what some trees show. An editable Input with a list popup now has the role `EditableComboBox` instead of `ComboBox`, so a target naming that role moves with it; a plain `Select` stays `ComboBox`. Kit dock panels draw uncached while accessibility is on, so session mode now lists panels it could miss before.

`run` exits 2 when started outside the pilot, 3 on a protocol mismatch and 1 when `open` fails or resolves to a window that is not open; the server passes the error and the log tail to the agent.

### Session mode

Session mode needs no code: it runs the app's normal debug binary. The tree comes from accessibility, so elements are as findable as the app makes them for a screen reader.

An element's id in session mode is its GPUI `accessibility_id`, which `.id(..)` does not set; without one, the element shows only by role and name. Give it the same string as its headless id, so one `id` target works in both modes:

```rust
div().id("board-error").test_support().accessibility_id("board-error")
```

A gpui-kit `Button` has its own `accessibility_id` builder method:

```rust
Button::new("open-board").accessibility_id("open-board").label("Open")
```

A cached view (`AnyView::cached`) leaves the accessibility tree on every frame that reuses it, so its elements stay drawn but cannot be found by id, role or name, by the pilot or by a screen reader. Draw cached views uncached while accessibility is on:

```rust
let sidebar = self.sidebar.clone();
if window.is_a11y_active() { sidebar.into_any_element() } else { sidebar.cached(style).into_any_element() }
```

### gpui-pilot.toml

Put this file at the project root. Both sections are optional, but a launch in a mode needs that mode's section.

```toml
[headless]
build = ["cargo", "build", "--manifest-path", "tools/my-app-pilot/Cargo.toml"]
binary = "tools/my-app-pilot/target/debug/my-app-pilot"

[session]
build = ["cargo", "build", "--bin", "my-app"]
binary = "target/debug/my-app"
binds = ["fixtures", "/srv/test-data:rw"]
network = "pasta"
refresh_hz = 60
```

| Key | Meaning |
| --- | --- |
| `binary` | Required. The program to launch, relative to the project root or absolute. It must be a debug build: a path with a `release` component is refused. |
| `build` | The build command as an argument list, run in the project root before each launch unless the launch passes `build: false`. Empty by default. |
| `args` | Arguments always passed to the app, before the launch call's own `args`. |
| `binds` | Used in session mode. Host paths mounted into the sandbox at the same path, read-only unless suffixed `:rw`. A relative path names a path in the project; it may not hold `..` or leave the project through a symlink. Paths that would expose the desktop session (`/run`, `/tmp/.X11-unix` and the like) are refused. |
| `network` | Session only: `none` (the default) or `pasta`. Headless always uses the host network, and setting it there is an error. |
| `refresh_hz` | The display refresh rate: 60, 120, 144 or 240. Default 144. In session mode, rates other than 60 accept only window widths the display timing can represent, and `launch` names the nearest widths that work. |

Unknown keys are an error, so a typo is reported rather than ignored. If you set `CARGO_TARGET_DIR`, point `binary` at the directory it names.

### Launching a git worktree

The server reads `gpui-pilot.toml` from the folder it was started in. To drive another branch checked out with `git worktree add`, pass that worktree's absolute path as `project_dir` to `launch`:

```json
{"mode": "headless", "project_dir": "/home/me/my-app/.worktrees/fix-sidebar"}
```

The config, the build command's working folder, `binary` and relative `binds` then come from the worktree, and a relative `pick_file` path or screenshot `save_to` resolves against it until the app closes. Only the server's own folder or a worktree of the same repository is accepted; another repository, a submodule, a relative path or a folder without `gpui-pilot.toml` is `InvalidArgument`. `keep_data` reuses kept data only from the same project folder.

A worktree builds into its own `target/`, so its first build is a cold one and can take much longer than a build at the root.

## Tools

Most tools take a target, which is one of:

- `{"id": ["sidebar", "save"]}`: an element path. The last segment is the element's own id and earlier ones are its ancestors in order, with gaps allowed. Segments are strings or non-negative integers.
- `{"id_suffix": "save"}`: an element whose own id ends with this text. In session mode both id targets match only an element's `accessibility_id`, which `.id(..)` does not set.
- `{"role": "Button", "name": "Save", "nth": 0}`: the nth element with this role and exact name (`nth` defaults to 0).
- `{"x": 120, "y": 40}`: a point in logical pixels relative to the window's content.

Actions wait for the target to be actionable (`timeout_ms`), then for the app to settle (`settle_ms`), before they reply. In headless mode settling also waits for the app's background work, so a long background job can use the whole budget; to time something during one, send the action with `settle_ms: 0` and `wait` for the element that shows the result.

| Tool | What it does |
| --- | --- |
| `launch` | Build and start the configured app in `headless` or `session` mode, with window size, scale, `args`, `env`, network, `host_ports`, `refresh_hz`, `keep_data`, `project_dir` (a git worktree to launch from) and `appearance` (headless: `light` or `dark`, default `dark`). Since v0.15.6 a width or height outside 64 to 8192, a scale outside 0.5 to 4, or a longer side over 8192 device pixels at that scale is refused with `InvalidArgument`. The reply's `pid` is the app's pid as the host or sandbox sees it; `host_pid` is its pid on the server's machine (equal to `pid` headless, and left out in session mode when it cannot be found). |
| `tree` | List the elements, including canvas shapes an app publishes and live regions, with their paths, roles, names, values, states and bounds, optionally only `within` one element. A row whose element has an accessibility description carries it as `description`, in both modes: a labelled gpui-kit Button's tooltip (an icon-only Button is named by its tooltip instead), a canvas shape's `set_description`, the `aria_description` of any element with an id and a role. It is reported as the app wrote it, even when it repeats the name, and targets never match on it. Up to and including v0.16.1 only headless canvas shapes carried one (since v0.15.7). A name (from v0.16.1), value or description over 2000 characters is cut to its first and last 400, with `name_chars`/`name_cut`, `value_chars`/`value_cut` or `description_chars`/`description_cut` beside it (a cut name no longer matches a role-and-name target; a live region's `value_slice` reads its whole text); `max_chars` shortens long runs of similar rows. The reply says whether the app settled first (`settled`) and how long that took (`settle_elapsed_ms`). In session mode `disabled` appears only on roles that can be read-only, such as checkboxes, radios, switches, sliders, selects, date pickers and text inputs (see Known limits). |
| `screenshot` | Capture the window, or one element, as a PNG. |
| `click` | Click an element or point, with a button, a click count (1 to 3) and held modifiers. A disabled target answers `Disabled`; in session mode only roles that can be read-only (checkboxes, radios, switches, sliders, selects, date pickers, text inputs and the like) read disabled, so a click on a disabled Button is sent (see Known limits). |
| `type` | Type text, optionally clicking a target first; `redact: true` keeps the text out of replies, as does typing into a focused input the app masks (`masked: true`). A focused multi-line input holding over 1 MiB also reads as masked, because the kit gives it no accessible value; `tree`'s `value_slice` cannot read such an input either, so read a file that large from disk. Text over 40 characters goes out in pieces of 40 (41 when a piece would end inside a CRLF), each with its own deadline, and a failure carries `typed`, a lower bound on the characters typed. A line break presses Enter in both backends (headless from v0.15.10); for verbatim multi-line text, set it with `clipboard` and press the paste key. In session mode a tab presses Tab, which moves focus as the key does. |
| `key` | Press a keystroke such as `enter` or `ctrl-s`. `hold: true` presses space-separated single keys (`shift space`, at most one that is not a modifier) and leaves them down across calls until `release: true` lets them up, so a test can hold Shift through a drag or Space through a pan; the reply's `held` lists what is still down. While keys are held, pointer actions carry the held modifiers, a keystroke folds them in (held `ctrl` plus `z` is ctrl-z), and `type`, `drop` and, in session mode, `pick_file` are refused. Session mode turns key repeat off, so a held key goes down once. Holding needs a v0.13.0 host. From a v0.15.11 host, headless `enter` and `tab` carry no text, as a keyboard sends them: an input that handles Enter and lets the key carry on no longer gains a newline as well. |
| `compose` | Drive the focused input as a desktop input method does. `text` sets the preedit, the marked, uncommitted text a CJK or dead-key input method shows, and a later call replaces it; `end` closes the composition: `commit` commits `text` or the preedit, `cancel` clears the preedit, and `deactivate` drops any preedit and marks the window inactive, as when focus moves to another window. From v0.14.2, `deactivate` works with no composition open and no focused input (an older host's refusal comes back as `Unsupported`), and leaves an already inactive window as it is; `commit` and `cancel` with nothing composing are refused. `target` clicks an element first to focus it. While a composition is open, a click, a drag or a targeted `type` commits the preedit first (from v0.15.9 only once its press is sent, so a call that fails before that leaves the composition open), while `key`, untargeted `type` and `drop` are refused until `compose` ends it. A deactivated window becomes active again on the next press, key, `type` or `compose`. The reply says whether a composition is open (`composing`), the preedit as the input reads it (`marked`, left out for a masked input), whether the input is masked (`masked`) and whether the window is active (`active`); `redact: true` keeps the text out of replies. Headless only, and needs a v0.14.0 host. |
| `scroll` | Scroll by logical pixels or by mouse wheel notches, with held modifiers. |
| `hover` | Move the pointer over an element or point. |
| `drag` | Press on one target, move in steps and release on another, with any mouse button and held modifiers. `hold: true` keeps the button down across calls, so keys such as Escape can go in between; a later `drag` without `from` continues from the pointer and releases, or holds again, and its reply names where the step began (`start`). While a button is held, actions that use the pointer, `resize` and `close`'s window mode are refused (in session mode `pick_file` can only cancel) until a `drag` releases it. |
| `drop` | Drop files or folders from outside onto a target, as a file manager would. Headless only. |
| `resize` | Resize the window's content to a size in logical pixels without moving the pointer. |
| `frames` | Start and stop a recording of the app's frames; the report gives frame intervals, frames over budget and wheel input latency. Headless reports also give `work`, the app's time per frame from its tick to the end of the render (it no longer includes pilot's own copy of the scene), and `render`, the renderer's CPU encode and submit of the scene within it, not the GPU finishing it. `render` is absent in session mode and when every frame read its pixels back, or the host is older than v0.15.2 (whose `work` also includes the readback and the scene copy); when any frame read back, `warnings` holds `readback_in_work`. Headless reports from v0.15.4 also give `phases`, GPUI's draw split into `request_layout` (the app's `render()` calls and building layout nodes), `prepaint` (layout compute, prepaint, deferred draws and tooltips; lazy lists render and lay out their rows here) and `paint` (painting elements into the scene, canvases included), each spread over the frames GPUI drew within their tick. They add up to at most `work`; a frame that only re-presented an already drawn scene carries none, and a frame that reused a cached view counts only the replay. From v0.15.4 the host is built with GPUI's profiler, which adds roughly 0.1 to 0.35 ms to `work` per frame at 1000 views, so compare `work` across that tag with care. Headless reports from v0.15.5 also give `gpu`, per frame the host did not read back: `fragments`, the fragment shader invocations (`count`, `median`, `p95`, `p99`, `max`), and `time`, the GPU time of the frame's render pass, absent when the adapter has no timestamp queries. `time` is wall time at whatever clock the GPU runs: a light headless load may never raise it out of a low-power state, and the same frame then reads several times slower (5.2 ms against 15.7 ms on one NVIDIA card), so a time under your budget is evidence and one over it is not until you know the clock (`nvidia-smi --query-gpu=pstate,clocks.sm` during the run); `fragments` does not depend on it. One invocation is one covered device pixel that passes the depth test, for one quad, within the quad's clip: opaque quads are drawn front to back, so stacked opaque quads count their visible pixels once, while each translucent quad counts its whole clipped area, layer on layer; at scale 2 a logical pixel is four. Other primitives (rounded or bordered quads, shadows, text, images) are counted too but their rule is not pinned. `fragments` does not move with clocks or load, so it checks a shading estimate, and `time` bounds it. Measuring is opt-in: build the pilot package with `features = ["gpu-stats"]` on its `gpui-pilot-host` dependency; without it there is no `gpu` and `warnings` holds `gpu_stats_off`. Run tests that record GPU stats one at a time (`--test-threads=1`): recording these queries from several threads of one process on one GPU crashed NVIDIA's driver (Xid 69) in testing, while one thread per process ran clean. Without pipeline statistics there is no `gpu` and `warnings` holds `gpu_stats_unsupported`; `gpu_stats_misaligned` means the counts could not be matched to frames, and `gpu_stats_failed` that a render failed or a GPU count was implausible (over 4096 layers of the window), after which the window reads every frame back and measures no more. `a11y: true` (headless only) keeps GPUI's accessibility tree built on every recorded frame, so its cost shows in `work`. Read it as a delta between recordings with and without `a11y` on the same build: the host is a debug-assertions build, so absolute numbers are inflated, and the measured difference (about 0.2 to 0.55 ms more per frame for 1000 leaves in the timing profile) is too unstable to gate on. While it is on, a kit menu that focuses itself during prepaint can crash a debug app (`AppCrashed`). The tree is built after the phases, so its cost shows in `work` but in no phase. |
| `dialog` | Read the GPUI prompt the app is showing, or answer it with a button label. |
| `pick_file` | Answer the app's open or save file dialog with paths, cancel it, or make it fail with a message (headless). |
| `clipboard` | Read the clipboard text, or replace it. |
| `wait` | Wait for an element to appear or disappear, or wait a number of milliseconds. |
| `close` | Close the app, by killing it or by closing its window as a window manager would (so the app can prompt), optionally keeping its data for the next launch. |

Each tool's full parameters and defaults are in the schema the server publishes over MCP, which an agent reads when it connects.

Errors carry a code such as `ElementNotFound` (with the nearest matches), `Ambiguous`, `Timeout`, `AppCrashed` (with the log tail), `BuildFailed`, `InvalidConfig`, `EnvironmentMissing` or `Unsupported`, so an agent can tell what went wrong.

## Driving by hand

`scripts/drive.py` starts the server as `<server> mcp` and runs one call per stdin line, `<tool> [json args]` (blank lines and `#` lines are skipped). It prints each call, its text and its structured content, saves screenshots as `shot-N.png` and each `tree` result as `tree-N.json`, and exits 1 if any call failed.

```sh
printf '%s\n' 'launch {"mode": "headless"}' \
  'tree' \
  'click {"target": {"role": "Button", "name": "Save"}}' \
  screenshot | scripts/drive.py --out shots
```

`--server PATH` names the server binary (default `$GPUI_PILOT`, else `gpui-pilot` on `PATH`); `--out DIR` is where files go (default `.`). It needs only python3. Run it from the project root, as an agent would.

## Known limits

- Linux only, and session mode needs KDE Plasma 6's KWin.
- The headless host and the session binary must be debug builds.
- One app per server at a time; launching another while one runs needs `replace: true`.
- `drop` is headless only.
- `appearance` on `launch` and `fail` on `pick_file` are headless only; session mode refuses them with `Unsupported`. `appearance: light` and `fail` need a v0.10.0 host, while `dark` works with any.
- `frames` with `a11y` is headless only; session mode refuses it with `Unsupported`.
- `compose` is headless only; session mode refuses it with `Unsupported`.
- In session mode a debug app that animates every frame from its first frame cannot answer accessibility requests, so its launch fails after about 20 s naming that; launch an optimised build or start the animation after launch.
- In session mode an app whose large accessibility tree moves every frame (about 1000 panning canvas shapes in a debug build, about 4000 in an optimised one) leaves its accessibility thread behind and its memory grows while the motion lasts. Tree reads (`tree`, `wait`, id targets) answer `Timeout` until the motion stops, so use point targets and screenshots while it moves. The AT-SPI registry may stop listing such an app; the pilot finds it by its pid and reads it again as soon as it answers. When several accessibility connections share that pid, tree reads also answer `Timeout`, until the registry lists the app again; `NotRunning` still means no connection with the pid exists.
- In session mode `disabled` comes from AT-SPI, which reports it only for roles that can be read-only, such as checkboxes, radios, switches, sliders, selects, date pickers, text inputs, lists and grids; such an element that is read-only but enabled reads `disabled` too, and `click` refuses it. A disabled Button, Toggle, Link, Tab or menu item shows no `disabled` there, so `click` on it sends the press (the app ignores it) instead of waiting and answering `Disabled` as headless does. Wait for the state that enables it before clicking. A disabled element that is selected, such as a disabled current tab, also shows no `selected` in session mode.
- Headless mode shares the host's network; use session mode with `none` or `pasta` when the app must not reach it.
- `frames` numbers are only meaningful when the app's dependencies are built optimised. Even then, headless times (`work`, `render`, `phases`) come from a build with debug assertions, which the host requires, so they can be well above a release build's; the report's `build` gives the opt level and `debug_assertions`. Compare them between recordings of the same build, and measure a release build of the app before quoting a time or planning a fix from one.
- The host pins gpui-kit 1.2.0; an app on another gpui-kit version needs a host release built for that version.

## Contributing

Issues and pull requests from anyone are welcome, first PRs included. Building gpui-pilot from source, the workspace layout, the tests and checks, CI, the conventions and how to send issues and PRs are in [CONTRIBUTING.md](CONTRIBUTING.md).

## Licence

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT licence](LICENSE-MIT), at your option.

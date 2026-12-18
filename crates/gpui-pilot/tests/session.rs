//! The session vocabulary end to end: rmcp client, server, sandbox, KWin and the windowed demo.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Pilot, alive, png};
use gpui_pilot_session::sandbox::{Network, preflight};
use serde_json::{Value, json};

/// True when the session suite should run; `network` names the tools this test needs.
fn session_tests(network: Network) -> bool {
    if std::env::var_os("GPUI_PILOT_SESSION_TESTS").as_deref() != Some("1".as_ref()) {
        eprintln!(
            "skipped: set GPUI_PILOT_SESSION_TESTS=1 to run session tests (they need bwrap, kwin_wayland and a GPU)"
        );
        return false;
    }
    if let Err(error) = preflight(network) {
        panic!("GPUI_PILOT_SESSION_TESTS=1 but the session cannot run: {error}");
    }
    true
}

fn windowed() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_gpui-pilot")).with_file_name("pilot-demo-windowed")
}

/// The demo built with the `timing` profile (dev with opt-level 3), beside `debug`.
fn timing_windowed() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_gpui-pilot"))
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("timing/pilot-demo-windowed")
}

/// Fails up front, naming the one command that builds them, when a timing-profile binary is
/// missing. A test does not build them itself: an optimised GPUI build takes minutes, so it
/// would hold a test thread (and the session tests' 5 s start timeout) hostage.
fn require_timing_bins(bins: &[&Path]) {
    if let Some(bin) = bins.iter().find(|bin| !bin.exists()) {
        panic!(
            "{} is missing; run `cargo build -p gpui-pilot -p pilot-demo --bins --profile timing` \
             first (honours CARGO_TARGET_DIR)",
            bin.display()
        );
    }
}

fn config() -> String {
    format!("[session]\nbinary = \"{}\"\n", windowed().display())
}

fn launch(network: &str) -> Value {
    json!({
        "mode": "session", "width": 1280, "height": 800, "scale": 1.5, "build": false,
        "network": network, "env": {"PILOT_DEMO_GREETING": "hello"}
    })
}

/// Every live descendant of `root`, found through the parent pids in `/proc/*/stat`.
fn descendants(root: u32) -> Vec<u32> {
    let mut parent = HashMap::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(after) = stat.rsplit(") ").next() else {
            continue;
        };
        if let Some(ppid) = after.split(' ').nth(1).and_then(|p| p.parse::<u32>().ok()) {
            parent.insert(pid, ppid);
        }
    }
    let mut found = vec![root];
    let mut at = 0;
    while at < found.len() {
        let current = found[at];
        found.extend(
            parent
                .iter()
                .filter(|(_, p)| **p == current)
                .map(|(c, _)| *c),
        );
        at += 1;
    }
    found.remove(0);
    found
}

/// The launch directory (the sandbox's `dir`): the parent of the reported `data_dir`.
fn launch_dir(launched: &Value) -> PathBuf {
    let dir = Path::new(launched["data_dir"].as_str().unwrap())
        .parent()
        .unwrap()
        .to_path_buf();
    assert!(dir.is_dir(), "{}", dir.display());
    dir
}

async fn assert_no_leaks(pilot: &Pilot, inside: Vec<u32>, dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while inside.iter().any(|p| alive(*p as u64)) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let left: Vec<_> = inside.iter().filter(|p| alive(**p as u64)).collect();
    assert!(left.is_empty(), "processes outlived close: {left:?}");
    assert!(
        !dir.exists(),
        "close left the sandbox directory {}",
        dir.display()
    );
    pilot.assert_bus_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn drives_the_windowed_demo_in_a_private_session() {
    if !session_tests(Network::None) {
        return;
    }
    assert!(
        windowed().exists(),
        "run `cargo build -p pilot-demo --bins` first"
    );
    let pilot = Pilot::start(Some(&config())).await;
    let launched = pilot.ok("launch", launch("none")).await;
    let dir = launch_dir(&launched);
    assert_eq!(launched["mode"], json!("session"));
    assert_eq!(
        (
            launched["window"]["w"].clone(),
            launched["window"]["scale"].clone()
        ),
        (json!(1280.0), json!(1.5))
    );
    assert_eq!(launched["settled"], json!(true));
    assert_eq!(
        launched["refresh_hz"],
        json!(143.838),
        "default 144 Hz at 1920x1200 device pixels"
    );

    let tree = pilot
        .ok("tree", json!({"wait_for": {"id": ["count"]}}))
        .await;
    let nodes = tree["nodes"].as_array().unwrap();
    assert!(
        nodes
            .iter()
            .any(|n| n["role"] == json!("Button") && n["name"] == json!("hello")),
        "launch.env reached the app: {tree}"
    );
    let quiet = pilot.result("tree", json!({"settle_ms": 3000})).await;
    let value = quiet
        .structured_content
        .clone()
        .expect("structured content");
    assert_eq!(value["settled"], json!(true), "{value}");
    assert!(
        value["settle_elapsed_ms"].as_u64().unwrap() >= 160,
        "{value}"
    );
    let line = common::text(&quiet);
    assert!(
        line.lines().next().unwrap().contains("; settled in "),
        "{line}"
    );
    let clicked = pilot
        .ok("click", json!({"target": {"id": ["count"]}}))
        .await;
    assert_eq!(
        (clicked["clicked"]["id"].clone(), clicked["settled"].clone()),
        (json!("count"), json!(true))
    );
    let before = png(&pilot.result("screenshot", json!({})).await);
    pilot
        .ok(
            "click",
            json!({"target": {"role": "Button", "name": "Count"}}),
        )
        .await;
    let after = png(&pilot.result("screenshot", json!({})).await);
    assert_ne!(before, after, "the counter changed the pixels");

    pilot
        .ok("type", json!({"text": "Hié", "target": {"id": ["name"]}}))
        .await;
    pilot.ok("type", json!({"text": "漢"})).await;
    pilot.ok("key", json!({"keys": "backspace"})).await;
    pilot
        .ok("scroll", json!({"target": {"id": ["name"]}, "dy": 40}))
        .await;
    let hovered = pilot
        .ok("hover", json!({"target": {"id": ["count"]}}))
        .await;
    assert_eq!(hovered["hovered"]["id"], json!("count"));
    let waited = pilot.ok("wait", json!({"ms": 100})).await;
    assert!(waited["waited_ms"].as_u64().unwrap() >= 100);

    let saved = pilot.root().join("saved.png");
    let shot = pilot.ok("screenshot", json!({"save_to": saved})).await;
    assert_eq!(shot["w"], json!(1920));
    assert!(std::fs::read(&saved).unwrap().starts_with(b"\x89PNG"));

    let inside = descendants(pilot.server_pid);
    assert!(
        inside.len() >= 5,
        "bwrap, the bus, KWin, the agent and the app: {inside:?}"
    );
    let closed = pilot.ok("close", json!({})).await;
    assert!(closed["log_tail"].is_string());
    assert_no_leaks(&pilot, inside, &dir).await;
}

/// A kit Select row is found by the same role-and-name target as in headless mode.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_kit_select_row_is_clicked_by_role_and_name() {
    if !session_tests(Network::None) {
        return;
    }
    let pilot = Pilot::start(Some(&config())).await;
    let launched = pilot.ok("launch", launch("none")).await;
    let dir = launch_dir(&launched);
    let tree = pilot
        .ok("tree", json!({"wait_for": {"id": ["count"]}}))
        .await;
    // The plain Select is the demo's bottom-most ComboBox; open it at its centre.
    let combo = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["role"] == json!("ComboBox"))
        .max_by(|a, b| {
            let y = |n: &Value| n["bounds"]["y"].as_f64().unwrap();
            y(a).total_cmp(&y(b))
        })
        .unwrap_or_else(|| panic!("no ComboBox: {tree}"))
        .clone();
    let b = &combo["bounds"];
    let centre = |at: &str, len: &str| b[at].as_f64().unwrap() + b[len].as_f64().unwrap() / 2.;
    pilot
        .ok(
            "click",
            json!({"target": {"x": centre("x", "w"), "y": centre("y", "h")}}),
        )
        .await;
    let row = json!({"role": "ListItem", "name": "green"});
    pilot
        .ok("wait", json!({"target": row, "timeout_ms": 5000}))
        .await;
    let clicked = pilot.ok("click", json!({"target": row})).await;
    assert_eq!(clicked["clicked"]["name"], json!("green"), "{clicked}");
    assert_eq!(clicked["clicked"]["role"], json!("ListItem"), "{clicked}");
    let inside = descendants(pilot.server_pid);
    pilot.ok("close", json!({})).await;
    assert_no_leaks(&pilot, inside, &dir).await;
}

/// The documented session limit: a disabled kit Button reads enabled through AT-SPI, so its
/// click is sent and succeeds; a disabled Checkbox's role carries the state, so it is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_click_on_a_disabled_button_is_sent_and_on_a_checkbox_refused() {
    if !session_tests(Network::None) {
        return;
    }
    let pilot = Pilot::start(Some(&config())).await;
    let launched = pilot.ok("launch", launch("none")).await;
    let dir = launch_dir(&launched);
    pilot
        .ok("tree", json!({"wait_for": {"id": ["agree"]}}))
        .await;
    let clicked = pilot
        .ok(
            "click",
            json!({"target": {"id": ["send"]}, "timeout_ms": 0}),
        )
        .await;
    assert_eq!(clicked["clicked"]["id"], json!("send"), "{clicked}");
    let refused = pilot
        .err(
            "click",
            json!({"target": {"id": ["agree"]}, "timeout_ms": 0}),
        )
        .await;
    assert_eq!(refused["code"], json!("Disabled"), "{refused}");
    let inside = descendants(pilot.server_pid);
    pilot.ok("close", json!({})).await;
    assert_no_leaks(&pilot, inside, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_launch_names_the_apps_pid_on_the_host() {
    if !session_tests(Network::None) {
        return;
    }
    let pilot = Pilot::start(Some(&config())).await;
    let launched = pilot.ok("launch", launch("none")).await;
    let dir = launch_dir(&launched);
    let pid = launched["pid"].as_u64().unwrap();
    let host_pid = launched["host_pid"]
        .as_u64()
        .unwrap_or_else(|| panic!("no host_pid: {launched}"));
    assert_ne!(host_pid, pid, "the sandbox has a pid namespace of its own");
    let status = std::fs::read_to_string(format!("/proc/{host_pid}/status")).unwrap();
    let nspid: Vec<u64> = status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    assert_eq!(nspid.first(), Some(&host_pid), "{status}");
    assert_eq!(nspid.last(), Some(&pid), "{status}");
    let comm = std::fs::read_to_string(format!("/proc/{host_pid}/comm")).unwrap();
    assert_eq!(comm.trim_end(), "pilot-demo-wind");
    let inside = descendants(pilot.server_pid);
    assert!(inside.contains(&(host_pid as u32)), "{inside:?}");
    pilot.ok("close", json!({})).await;
    assert_no_leaks(&pilot, inside, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pasta_network_mode_drives_and_tears_down_too() {
    if !session_tests(Network::Pasta) {
        return;
    }
    let pilot = Pilot::start(Some(&config())).await;
    let launched = pilot.ok("launch", launch("pasta")).await;
    let dir = launch_dir(&launched);
    let host_pid = launched["host_pid"]
        .as_u64()
        .unwrap_or_else(|| panic!("no host_pid under pasta: {launched}"));
    let comm = std::fs::read_to_string(format!("/proc/{host_pid}/comm")).unwrap();
    assert_eq!(comm.trim_end(), "pilot-demo-wind");
    let clicked = pilot
        .ok("click", json!({"target": {"id": ["count"]}}))
        .await;
    assert_eq!(clicked["settled"], json!(true));
    let inside = descendants(pilot.server_pid);
    assert!(
        inside.iter().any(|p| {
            std::fs::read_to_string(format!("/proc/{p}/comm")).is_ok_and(|c| c.starts_with("passt"))
        }),
        "pasta (comm passt.*) wraps the sandbox in the server's process tree: {inside:?}"
    );
    pilot.ok("close", json!({})).await;
    assert_no_leaks(&pilot, inside, &dir).await;
}

/// Launches under `network`, sits idle past tokio's 10 s blocking-thread keep-alive, and
/// requires the app to still be alive and answering (#64: the sandbox died with that thread).
async fn an_idle_session_survives(network: &str) {
    let pilot = Pilot::start(Some(&config())).await;
    let launched = pilot.ok("launch", launch(network)).await;
    let dir = launch_dir(&launched);
    let host_pid = launched["host_pid"]
        .as_u64()
        .unwrap_or_else(|| panic!("no host_pid: {launched}"));
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert!(alive(host_pid), "the app died while the launch sat idle");
    let tree = pilot.ok("tree", json!({})).await;
    assert!(!tree["nodes"].as_array().unwrap().is_empty(), "{tree}");
    let inside = descendants(pilot.server_pid);
    pilot.ok("close", json!({})).await;
    assert_no_leaks(&pilot, inside, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_session_outlives_the_blocking_pool_keep_alive() {
    if session_tests(Network::None) {
        an_idle_session_survives("none").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_pasta_session_outlives_the_blocking_pool_keep_alive() {
    if session_tests(Network::Pasta) {
        an_idle_session_survives("pasta").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pick_file_stages_host_files_and_the_clipboard_reaches_the_app() {
    if !session_tests(Network::None) {
        return;
    }
    let pilot = Pilot::start(Some(&config())).await;
    let dir = launch_dir(&pilot.ok("launch", launch("none")).await);
    std::fs::write(pilot.root().join("fixture.txt"), "from the host").unwrap();
    let open = json!({"target": {"role": "Button", "name": "Open"}});

    pilot.ok("click", open.clone()).await;
    let opened = pilot
        .ok("pick_file", json!({"paths": ["fixture.txt"]}))
        .await;
    // The pick dirs live in a `gp-` sibling of the launch dir, found from the staged path.
    let staged = PathBuf::from(opened["paths"][0].as_str().unwrap());
    let pick = staged.ancestors().nth(3).unwrap().to_path_buf();
    assert!(
        pick != dir && pick.parent() == dir.parent(),
        "{}",
        pick.display()
    );
    assert!(
        pick.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("gp-")
    );
    assert_eq!(staged, pick.join("in/1/fixture.txt"));
    assert_eq!(
        (opened["answered"].clone(), opened["paths"].clone()),
        (json!("open"), json!([staged]))
    );
    assert_eq!(std::fs::read_to_string(&staged).unwrap(), "from the host");

    pilot
        .ok(
            "click",
            json!({"target": {"role": "Button", "name": "Save"}}),
        )
        .await;
    let over = pilot
        .err("pick_file", json!({"paths": ["fixture.txt"]}))
        .await;
    assert_eq!(
        over["code"],
        json!("InvalidArgument"),
        "overwriting an existing file is unsupported"
    );
    let saved = pilot
        .ok("pick_file", json!({"paths": ["report.txt"]}))
        .await;
    let redirected = pick.join("out/3/report.txt");
    assert_eq!(
        (saved["answered"].clone(), saved["paths"].clone()),
        (json!("save"), json!([redirected]))
    );

    pilot.ok("click", open).await;
    let cancelled = pilot.ok("pick_file", json!({"cancel": true})).await;
    assert_eq!(cancelled["answered"], json!("cancelled"));
    let none = pilot
        .err("pick_file", json!({"cancel": true, "timeout_ms": 300}))
        .await;
    assert_eq!(none["code"], json!("Timeout"));

    let clip = pilot.ok("clipboard", json!({"set": "héllo ✓"})).await;
    assert_eq!(clip["text"], json!("héllo ✓"));
    pilot
        .ok("type", json!({"text": "a漢", "target": {"id": ["name"]}}))
        .await;
    pilot.ok("key", json!({"keys": "ctrl-a ctrl-c"})).await;
    assert_eq!(pilot.ok("clipboard", json!({})).await["text"], json!("a漢"));
    pilot.ok("close", json!({})).await;
    assert!(
        !pick.exists(),
        "close left the pick directory {}",
        pick.display()
    );
    pilot.assert_bus_untouched();
}

fn notes_launch() -> Value {
    shapes_launch(&["--notes-bytes", "0"])
}

/// The textarea's whole text, read back through a select-all copy.
async fn copied_notes(pilot: &Pilot) -> Value {
    pilot.ok("key", json!({"keys": "ctrl-a ctrl-c"})).await;
    pilot.ok("clipboard", json!({})).await["text"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newline_in_session_text_breaks_the_line() {
    if !session_tests(Network::None) {
        return;
    }
    let pilot = Pilot::start(Some(&config())).await;
    pilot.ok("launch", notes_launch()).await;
    pilot
        .ok("type", json!({"text": "a\nb", "target": {"id": ["notes"]}}))
        .await;
    assert_eq!(copied_notes(&pilot).await, json!("a\nb"));
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_session_type_answers_and_types_every_character() {
    if !session_tests(Network::None) {
        return;
    }
    // A debug demo handles each key far slower than EIS sends them and lags the reply badly;
    // the optimised demo keeps up.
    let demo = timing_windowed();
    require_timing_bins(&[&demo]);
    let config = format!("[session]\nbinary = \"{}\"\n", demo.display());
    let pilot = Pilot::start(Some(&config)).await;
    pilot.ok("launch", notes_launch()).await;
    pilot
        .ok("click", json!({"target": {"id": ["notes"]}}))
        .await;
    // Long enough that one unchunked request would outlast its reply deadline.
    let text = "abcdefghij".repeat(160);
    pilot
        .ok(
            "type",
            json!({"text": text, "timeout_ms": 0, "settle_ms": 0}),
        )
        .await;
    // The reply does not wait for the app to handle every key, so the copy may come early.
    let mut copied = Value::Null;
    for _ in 0..20 {
        copied = copied_notes(&pilot).await;
        if copied == json!(text) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(copied.as_str().map(str::len), Some(1600), "{copied}");
    assert_eq!(copied, json!(text));
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_type_of_shifted_text_lands_exactly_and_fast() {
    const TEST: &str = "a_session_type_of_shifted_text_lands_exactly_and_fast";
    if !session_tests(Network::None) || common::load::timing_skipped(TEST) {
        return;
    }
    let demo = timing_windowed();
    require_timing_bins(&[&demo]);
    let config = format!("[session]\nbinary = \"{}\"\n", demo.display());
    let pilot = Pilot::start(Some(&config)).await;
    pilot.ok("launch", notes_launch()).await;
    pilot
        .ok("click", json!({"target": {"id": ["notes"]}}))
        .await;
    // A scrambled mix of plain, shifted and AltGr keys, so a dropped, doubled, reordered or
    // wrongly cased key changes the copy.
    let keys: Vec<char> = "abcXYZ019 !@#$%&*()_+{}:<>?-=[];,./é".chars().collect();
    let text: String = (0..400usize)
        .map(|i| keys[(i * 7 + i / keys.len()) % keys.len()])
        .collect();
    let started = Instant::now();
    pilot
        .ok(
            "type",
            json!({"text": text, "timeout_ms": 0, "settle_ms": 0}),
        )
        .await;
    let copied = copied_notes(&pilot).await;
    let elapsed = started.elapsed();
    assert_eq!(copied, json!(text));
    // At 20 ms a key, 400 take 8 s; the bound leaves the app room under load.
    assert!(
        elapsed < Duration::from_secs(4),
        "400 typed characters took {elapsed:?} to reach the app; {}",
        common::load::report()
    );
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_data_restarts_the_session_on_the_same_home() {
    if !session_tests(Network::None) {
        return;
    }
    let pilot = Pilot::start(Some(&config())).await;
    let mut args = launch("none");
    args["env"]["PILOT_DEMO_PERSIST"] = json!("1");
    let first = pilot.ok("launch", args.clone()).await;
    assert_eq!(first["reused"], json!(false));
    let dir = launch_dir(&first);
    let clicks = dir.join("home/clicks");
    pilot
        .ok("click", json!({"target": {"id": ["count"]}}))
        .await;
    pilot
        .ok("click", json!({"target": {"id": ["count"]}}))
        .await;
    assert_eq!(std::fs::read_to_string(&clicks).unwrap(), "2");
    let inside = descendants(pilot.server_pid);
    let closed = pilot.ok("close", json!({"keep_data": true})).await;
    assert_eq!(closed["data_dir"], first["data_dir"]);
    let deadline = Instant::now() + Duration::from_secs(3);
    while inside.iter().any(|p| alive(*p as u64)) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    args["keep_data"] = json!(true);
    let second = pilot.ok("launch", args).await;
    assert_eq!(second["reused"], json!(true));
    assert_eq!(launch_dir(&second), dir);
    pilot
        .ok("tree", json!({"wait_for": {"id": ["count"]}}))
        .await;
    pilot
        .ok("click", json!({"target": {"id": ["count"]}}))
        .await;
    assert_eq!(
        std::fs::read_to_string(&clicks).unwrap(),
        "3",
        "the app restored its count"
    );
    let inside = descendants(pilot.server_pid);
    pilot.ok("close", json!({})).await;
    assert_no_leaks(&pilot, inside, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_scroll_and_window_close_reach_the_session_app() {
    if !session_tests(Network::None) {
        return;
    }
    let pilot = Pilot::start(Some(&config())).await;
    let mut args = launch("none");
    args["env"]["PILOT_DEMO_GUARD_CLOSE"] = json!("1");
    let launched = pilot.ok("launch", args).await;
    let dir = launch_dir(&launched);
    pilot
        .ok("tree", json!({"wait_for": {"id": ["name"]}}))
        .await;
    pilot
        .ok(
            "scroll",
            json!({"target": {"id": ["name"]}, "dy": 15, "modifiers": ["ctrl"]}),
        )
        .await;
    pilot
        .ok(
            "tree",
            json!({"wait_for": {"role": "Button", "name": "Zoom 1"}}),
        )
        .await;
    let kept = pilot.ok("close", json!({"mode": "window"})).await;
    assert_eq!(kept["closed"], json!(false), "{kept}");
    pilot
        .ok("tree", json!({"wait_for": {"id": ["count"]}}))
        .await;
    let inside = descendants(pilot.server_pid);
    pilot.ok("close", json!({})).await;
    assert_no_leaks(&pilot, inside, &dir).await;

    let launched = pilot.ok("launch", launch("none")).await;
    let dir = launch_dir(&launched);
    pilot
        .ok("tree", json!({"wait_for": {"id": ["count"]}}))
        .await;
    let inside = descendants(pilot.server_pid);
    let closed = pilot.ok("close", json!({"mode": "window"})).await;
    assert_eq!(closed["closed"], json!(true), "{closed}");
    assert_no_leaks(&pilot, inside, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pasta_host_ports_reach_a_local_server_and_none_does_not() {
    if !session_tests(Network::Pasta) {
        return;
    }
    let button = |name: &str| json!({"role": "Button", "name": name});
    for (network, expected) in [("pasta", "fetched: hello"), ("none", "fetch failed")] {
        let port = common::serve_once("hello");
        // The config default supplies pasta; the launch names only `none` explicitly.
        let pilot = Pilot::start(Some(&format!("{}network = \"pasta\"\n", config()))).await;
        let mut args = launch(network);
        if network == "pasta" {
            args.as_object_mut().unwrap().remove("network");
            args["host_ports"] = json!([port]);
        }
        args["args"] = json!(["--fetch", format!("http://127.0.0.1:{port}/")]);
        let launched = pilot.ok("launch", args).await;
        assert_eq!(launched["network"], json!(network));
        let dir = launch_dir(&launched);
        pilot.ok("click", json!({"target": button("Fetch")})).await;
        pilot
            .ok(
                "tree",
                json!({"wait_for": button(expected), "timeout_ms": 10000}),
            )
            .await;
        let inside = descendants(pilot.server_pid);
        pilot.ok("close", json!({})).await;
        assert_no_leaks(&pilot, inside, &dir).await;
        pilot.assert_bus_untouched();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn launch_arg_paths_are_bound_read_write_into_the_sandbox() {
    if !session_tests(Network::None) {
        return;
    }
    // Outside /tmp, like a collection under ~/.cache.
    let shared = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    std::fs::write(shared.path().join("hello.txt"), "hi").unwrap();
    let pilot = Pilot::start(Some(&config())).await;
    let mut args = launch("none");
    args["args"] = json!(["--dir", shared.path()]);
    let launched = pilot.ok("launch", args).await;
    let dir = launch_dir(&launched);
    let button = |name: &str| json!({"role": "Button", "name": name});
    pilot
        .ok("tree", json!({"wait_for": button("listing: hello.txt")}))
        .await;
    pilot.ok("click", json!({"target": button("Touch")})).await;
    let touched = shared.path().join("touched");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !touched.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(std::fs::read_to_string(&touched).unwrap(), "pilot-demo");
    let inside = descendants(pilot.server_pid);
    pilot.ok("close", json!({})).await;
    assert_no_leaks(&pilot, inside, &dir).await;

    // A path that reaches the desktop session is refused before anything starts.
    let pilot = Pilot::start(Some(&config())).await;
    let mut args = launch("none");
    args["args"] = json!(["--dir", "/run"]);
    assert_eq!(
        pilot.err("launch", args).await["code"],
        json!("InvalidArgument")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_session_output_runs_at_the_requested_rate_or_refuses() {
    if !session_tests(Network::None) {
        return;
    }
    assert!(
        windowed().exists(),
        "run `cargo build -p pilot-demo --bins` first"
    );
    let pilot = Pilot::start(Some(&config())).await;
    let at = |hz: u32, width: u32| {
        json!({"mode": "session", "width": width, "height": 800, "scale": 1.0, "build": false,
               "replace": true, "refresh_hz": hz})
    };
    let odd = pilot.err("launch", at(144, 1100)).await;
    assert_eq!(odd["code"], json!("InvalidArgument"), "{odd}");
    let fast = pilot.ok("launch", at(144, 1280)).await;
    assert_eq!(fast["refresh_hz"], json!(143.832));
    let slow = pilot.ok("launch", at(60, 1280)).await;
    assert_eq!(slow["refresh_hz"], json!(60.0));
    let fastest = pilot.ok("launch", at(240, 1280)).await;
    assert_eq!(fastest["refresh_hz"], json!(239.776));
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn session_frames_follow_the_output_under_fast_notches() {
    if !session_tests(Network::None)
        || common::load::timing_skipped("session_frames_follow_the_output_under_fast_notches")
    {
        return;
    }
    let demo = timing_windowed();
    require_timing_bins(&[&demo]);
    let pilot = Pilot::start(Some(&format!(
        "[session]\nbinary = \"{}\"\n",
        demo.display()
    )))
    .await;
    let launched = pilot
        .ok(
            "launch",
            json!({"mode": "session", "width": 1280, "height": 800, "scale": 1.0,
                   "build": false, "args": ["--list"]}),
        )
        .await;
    assert_eq!(launched["refresh_hz"], json!(143.832));
    assert_eq!(
        pilot.ok("frames", json!({"action": "start"})).await,
        json!({"refresh_mhz": 143_832})
    );
    // Notches 5 ms apart outpace the output, so every vblank has a frame due.
    pilot
        .ok(
            "scroll",
            json!({"target": {"x": 640, "y": 380}, "notches": 100, "notch_ms": 5, "settle_ms": 0}),
        )
        .await;
    pilot.ok("wait", json!({"ms": 100})).await;
    let report = pilot.ok("frames", json!({"action": "stop"})).await;
    let period = 1e6 / 143_832.0;
    let load = common::load::report();
    let median = report["intervals"]["median_ms"]
        .as_f64()
        .expect("intervals");
    assert!(
        (median - period).abs() <= 0.5,
        "median {median} ms against a {period} ms period: {report}; {load}"
    );
    assert!(report["frames"].as_u64().unwrap() >= 50, "{report}; {load}");
    // The last notches' frames may race the stop, so 95 of 100 suffice.
    assert!(
        report["latency"]["count"].as_u64().unwrap() >= 95,
        "{report}; {load}"
    );
    assert!(
        report.get("work").is_none() && report.get("build").is_none(),
        "{report}"
    );
    assert!(
        report.get("render").is_none(),
        "session frames measure no render: {report}"
    );
    assert!(
        report.get("phases").is_none(),
        "session frames carry no draw phases: {report}"
    );
    assert!(
        report.get("gpu").is_none(),
        "session frames carry no GPU stats: {report}"
    );
    assert_eq!(report["warnings"], json!([]), "{report}");
    pilot.ok("close", json!({})).await;
}

/// The server, and so its agent, built with the `timing` profile, whose captures are as fast as
/// a release build's; beside `debug`.
fn timing_server() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_gpui-pilot"))
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("timing/gpui-pilot")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_screenshot_after_a_click_shows_the_apps_last_frame() {
    if !session_tests(Network::None)
        || common::load::timing_skipped("a_screenshot_after_a_click_shows_the_apps_last_frame")
    {
        return;
    }
    let (server, demo) = (timing_server(), timing_windowed());
    require_timing_bins(&[&server, &demo]);
    let config = format!("[session]\nbinary = \"{}\"\n", demo.display());
    let pilot = Pilot::start_with(&server, Some(&config)).await;
    pilot
        .ok(
            "launch",
            json!({"mode": "session", "width": 1280, "height": 800, "scale": 1.0,
                   "build": false, "args": ["--late-paint-ms", "150"]}),
        )
        .await;
    // Each click paints a pending label at once and the count 150 ms later: a gap that two
    // captures 50 ms apart fit inside, but the 160 ms quiet window does not.
    for n in 1..=5 {
        let clicked = pilot
            .ok("click", json!({"target": {"id": ["repaint"]}}))
            .await;
        assert_eq!(clicked["settled"], json!(true), "click {n}");
        let shot = png(&pilot.result("screenshot", json!({})).await);
        pilot.ok("wait", json!({"ms": 500})).await;
        let truth = png(&pilot.result("screenshot", json!({})).await);
        assert!(
            shot == truth,
            "click {n}: the screenshot showed a frame before the app's last; {}",
            common::load::report()
        );
    }
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_screenshot_after_a_settled_tree_shows_a_long_final_frame() {
    if !session_tests(Network::None)
        || common::load::timing_skipped(
            "a_screenshot_after_a_settled_tree_shows_a_long_final_frame",
        )
    {
        return;
    }
    let (server, demo) = (timing_server(), timing_windowed());
    require_timing_bins(&[&server, &demo]);
    let config = format!("[session]\nbinary = \"{}\"\n", demo.display());
    let pilot = Pilot::start_with(&server, Some(&config)).await;
    pilot
        .ok(
            "launch",
            json!({"mode": "session", "width": 1280, "height": 800, "scale": 1.0, "build": false,
                   "args": ["--ticker-ms", "2000", "--ticker-heavy", "20000"]}),
        )
        .await;
    // The label ticks faster than the quiet window until the Done frame, which takes about
    // 480 ms to draw: settle must wait for that frame, not the pixel gap it leaves.
    for n in 1..=3 {
        pilot
            .ok("click", json!({"target": {"id": ["ticker"]}}))
            .await;
        pilot.ok("tree", json!({"settle_ms": 4000})).await;
        let shot = png(&pilot.result("screenshot", json!({})).await);
        pilot.ok("wait", json!({"ms": 3000})).await;
        let truth = png(&pilot.result("screenshot", json!({})).await);
        assert!(
            shot == truth,
            "run {n}: the screenshot after a settled tree showed a frame before the app's last; {}",
            common::load::report()
        );
    }
    pilot.ok("close", json!({})).await;
}

/// A session launch at scale 1, where shape extents are whole logical pixels.
fn shapes_launch(args: &[&str]) -> Value {
    json!({"mode": "session", "width": 1280, "height": 800, "scale": 1.0, "build": false,
           "network": "none", "args": args})
}

/// The node in a session `tree` reply whose own accessible id is `id`.
fn by_id(tree: &Value, id: &str) -> Value {
    tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == json!(id))
        .unwrap_or_else(|| panic!("no `{id}` in the tree"))
        .clone()
}

/// How many nodes in a session `tree` reply carry a `shape-<i>` id.
fn shapes_in(tree: &Value) -> usize {
    tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["id"].as_str().is_some_and(|id| id.starts_with("shape-")))
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_debug_app_animating_from_launch_fails_fast_naming_why() {
    if !session_tests(Network::None) {
        return;
    }
    // A debug demo panning 400 shapes from its first frame never answers AT-SPI (#45).
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = shapes_launch(&["--board-shapes", "400", "--board-autopan-now"]);
    launch["settle_ms"] = json!(0);
    let started = Instant::now();
    let failed = pilot.err("launch", launch).await;
    let took = started.elapsed();
    assert_eq!(failed["code"], json!("LaunchFailed"), "{failed}");
    let message = failed["message"].as_str().unwrap();
    assert!(message.contains("not answering"), "{message}");
    assert!(
        took < Duration::from_secs(25),
        "launch failed after {took:?}: {message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_board_panning_from_startup_still_launches() {
    if !session_tests(Network::None) {
        return;
    }
    // A debug demo panning 400 shapes from its first frame never answers AT-SPI, so the
    // optimised build stands in for a real app, as in the spike.
    let demo = timing_windowed();
    require_timing_bins(&[&demo]);
    let config = format!("[session]\nbinary = \"{}\"\n", demo.display());
    let pilot = Pilot::start(Some(&config)).await;
    let mut launch = shapes_launch(&["--board-shapes", "400", "--board-autopan-now"]);
    // The pixels never settle while the board pans; only the tree's stability is under test.
    launch["settle_ms"] = json!(0);
    pilot.ok("launch", launch).await;
    let mut xs = Vec::new();
    for _ in 0..5 {
        let tree = pilot.ok("tree", json!({"settle_ms": 0})).await;
        assert_eq!(shapes_in(&tree), 400);
        xs.push(by_id(&tree, "shape-0")["bounds"]["x"].as_f64().unwrap());
    }
    assert!(
        xs.windows(2).any(|w| w[0] != w[1]),
        "the shapes never moved: {xs:?}"
    );
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_drags_two_ends_share_one_timeout() {
    if !session_tests(Network::None) {
        return;
    }
    let demo = timing_windowed();
    require_timing_bins(&[&demo]);
    let config = format!("[session]\nbinary = \"{}\"\n", demo.display());
    let pilot = Pilot::start(Some(&config)).await;
    let mut launch = shapes_launch(&["--board-shapes", "4", "--board-autopan-now"]);
    launch["settle_ms"] = json!(0);
    pilot.ok("launch", launch).await;
    // The panning shape never holds still, so resolving the drop end spends the whole
    // timeout; a missing source must then fail at once instead of waiting a second timeout.
    let started = Instant::now();
    let failed = pilot
        .err(
            "drag",
            json!({"from": {"id": ["nope"]}, "to": {"id": ["shape-1"]},
                   "timeout_ms": 1500, "settle_ms": 0}),
        )
        .await;
    let took = started.elapsed();
    assert_eq!(failed["code"], json!("ElementNotFound"), "{failed}");
    assert!(
        failed["message"].as_str().unwrap().contains("nope"),
        "{failed}"
    );
    assert!(
        took < Duration::from_millis(2600),
        "a 1500 ms drag took {took:?}; {}",
        common::load::report()
    );
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_covered_or_clipped_shape_is_clicked_where_only_it_is_drawn() {
    if !session_tests(Network::None) {
        return;
    }
    assert!(
        windowed().exists(),
        "run `cargo build -p pilot-demo --bins` first"
    );
    for scale in [1.0, 2.0] {
        let pilot = Pilot::start(Some(&config())).await;
        let mut launch = shapes_launch(&["--board-shapes", "4"]);
        launch["scale"] = json!(scale);
        pilot.ok("launch", launch).await;
        // shape-3 covers shape-2's centre: a centre click would select shape-3.
        let clicked = pilot
            .ok("click", json!({"target": {"id": ["shape-2"]}}))
            .await;
        assert_eq!(clicked["clicked"]["id"], json!("shape-2"), "scale {scale}");
        let tree = pilot.ok("tree", json!({})).await;
        assert_eq!(
            by_id(&tree, "shape-2")["selected"],
            json!(true),
            "scale {scale}: {tree}"
        );
        assert_eq!(
            by_id(&tree, "shape-3")["selected"],
            json!(false),
            "scale {scale}: {tree}"
        );
        // shape-0's centre is on the board's left edge, where the board clips it.
        pilot
            .ok("click", json!({"target": {"id": ["shape-0"]}}))
            .await;
        let tree = pilot.ok("tree", json!({})).await;
        assert_eq!(
            by_id(&tree, "shape-0")["selected"],
            json!(true),
            "scale {scale}: {tree}"
        );
        pilot.ok("close", json!({})).await;
    }
}

fn headless_config() -> String {
    format!(
        "[headless]\nbinary = \"{}\"\n",
        common::pilot_demo().display()
    )
}

/// The node in a headless `tree` reply whose path ends in `own`.
fn by_path_end(tree: &Value, own: &str) -> Value {
    tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["path"].as_array().and_then(|p| p.last()) == Some(&json!(own)))
        .unwrap_or_else(|| panic!("no `{own}` in the headless tree"))
        .clone()
}

/// The centre of the `Pan` button in a `tree` reply, as a point target.
fn pan_point(tree: &Value) -> Value {
    let pan = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["role"] == json!("Button") && n["name"] == json!("Pan"))
        .unwrap_or_else(|| panic!("no Pan button: {tree}"));
    let b = |k: &str| pan["bounds"][k].as_f64().unwrap();
    json!({"x": b("x") + b("w") / 2., "y": b("y") + b("h") / 2.})
}

fn assert_parity(session: &Value, headless: &Value, when: &str) {
    for i in 0..4u64 {
        let own = format!("shape-{i}");
        let (s, h) = (by_id(session, &own), by_path_end(headless, &own));
        assert_eq!(
            s["role"],
            json!("Panel"),
            "{when} {own}: session roles are AT-SPI names"
        );
        assert_eq!(h["role"], json!("Group"), "{when} {own}");
        assert_eq!(s["name"], h["name"], "{when} {own}");
        assert_eq!(s["selected"], h["selected"], "{when} {own}");
        assert_eq!(
            s["path"].as_array().unwrap().last(),
            Some(&json!(i)),
            "{when} {own}: the child index is the push order"
        );
        for k in ["x", "y", "w", "h"] {
            let (a, b) = (
                s["bounds"][k].as_f64().unwrap(),
                h["bounds"][k].as_f64().unwrap(),
            );
            assert!(
                (a - b).abs() <= 1.,
                "{when} {own} {k}: session {a}, headless {b}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn session_shapes_read_and_act_like_headless_ones() {
    if !session_tests(Network::None) {
        return;
    }
    assert!(
        windowed().exists(),
        "run `cargo build -p pilot-demo --bins` first"
    );
    let session = Pilot::start(Some(&config())).await;
    let headless = Pilot::start(Some(&headless_config())).await;
    let args = ["--board-shapes", "4"];
    session.ok("launch", shapes_launch(&args)).await;
    headless
        .ok(
            "launch",
            json!({"mode": "headless", "width": 1280, "height": 800, "scale": 1.0,
                   "build": false, "args": args}),
        )
        .await;
    let (s, h) = (
        session.ok("tree", json!({})).await,
        headless.ok("tree", json!({})).await,
    );
    assert_parity(&s, &h, "at rest");
    let before = by_id(&s, "shape-0")["bounds"]["x"].as_f64().unwrap();

    for pilot in [&session, &headless] {
        pilot
            .ok("click", json!({"target": {"id": ["shape-1"]}}))
            .await;
    }
    session.ok("click", json!({"target": pan_point(&s)})).await;
    headless.ok("click", json!({"target": pan_point(&h)})).await;
    let (s, h) = (
        session.ok("tree", json!({})).await,
        headless.ok("tree", json!({})).await,
    );
    assert_parity(&s, &h, "after a select and a pan");
    assert_eq!(by_id(&s, "shape-1")["selected"], json!(true), "{s}");
    let after = by_id(&s, "shape-0")["bounds"]["x"].as_f64().unwrap();
    assert!(
        (after - before - 30.).abs() <= 1.,
        "the pan moved shape-0: {before} -> {after}"
    );
    session.ok("close", json!({})).await;
    headless.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_tree_of_400_shapes_reads_within_its_budget() {
    const TEST: &str = "a_session_tree_of_400_shapes_reads_within_its_budget";
    if !session_tests(Network::None) || common::load::timing_skipped(TEST) {
        return;
    }
    let (server, demo) = (timing_server(), timing_windowed());
    require_timing_bins(&[&server, &demo]);
    let config = format!("[session]\nbinary = \"{}\"\n", demo.display());
    let pilot = Pilot::start_with(&server, Some(&config)).await;
    pilot
        .ok("launch", shapes_launch(&["--board-shapes", "400"]))
        .await;
    let tree = pilot.ok("tree", json!({})).await;
    assert_eq!(shapes_in(&tree), 400);
    // Three times the slowest tree call measured with the cache walk; see
    // docs/research/2026-11-26-session-walk-budget.md.
    const BUDGET_MS: f64 = 70.;
    // Other jobs saturating the CPUs slow every read, so a miss on busy CPUs measures again
    // after waiting for a quieter second; only a round within budget passes.
    const ROUNDS: u32 = 3;
    let mut rounds = Vec::new();
    // Only `Pass` leaves the loop; `Fail` panics.
    loop {
        let round = rounds.len() as u32 + 1;
        let mut ms = Vec::new();
        let measuring = common::load::cpu_time();
        for _ in 0..10 {
            let started = Instant::now();
            pilot
                .ok("tree", json!({"settle_ms": 0, "max_chars": 2000}))
                .await;
            ms.push(started.elapsed().as_secs_f64() * 1000.);
        }
        let busy = common::load::busy_since(measuring);
        let load = common::load::report_measured(busy);
        ms.sort_by(f64::total_cmp);
        let p95 = ms[9];
        eprintln!("tree at 400 shapes, round {round}, ms sorted: {ms:?}; {load}");
        rounds.push(format!("round {round}: {ms:?}; {load}"));
        match common::load::after_round(p95, BUDGET_MS, busy, round, ROUNDS) {
            common::load::Round::Pass => break,
            common::load::Round::Retry => {
                let waited = tokio::task::spawn_blocking(common::load::wait_quieter)
                    .await
                    .expect("the quiet wait does not panic");
                eprintln!("round {round} overloaded, measuring again after {waited:?}");
            }
            common::load::Round::Fail => panic!(
                "p95 of 10 tree reads at 400 shapes is {p95:.1} ms, over {BUDGET_MS} ms; {} \
                 rounds, all over budget:\n{}",
                rounds.len(),
                rounds.join("\n")
            ),
        }
    }
    pilot.ok("close", json!({})).await;
}
